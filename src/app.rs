use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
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

use crate::archive;
use crate::config::{self, Config, FilerFontSize, JumpEntry, ThemeName};
use crate::fs::{
    self, build_rows, BinaryPreview, DiskInfo, EditorPreset, Entry, EntryKind, ImageExif,
    JumpResult, Listing, Preview, SortKey, SortSpec, TextPreview, TransferOp, TransferOutcome,
    TransferProgress,
};
use crate::plugin::{self, Plugin, PluginAction};
use crate::remote;
use crate::shell;
use crate::sprites;
use crate::theme::{self, body_font, display_bold_font, display_font, mono_font, Palette};

const ROW_H: f32 = 26.0;
const TOPBAR_H: f32 = 50.0;
const FNBAR_H: f32 = 40.0;
const HEADER_H: f32 = 34.0;
const HISTORY_LIMIT: usize = 256;
const SAVED_TARGET_LIMIT: usize = 16;
const SAVED_TARGET_MAX_BYTES: usize = 2048;
const MENU_PAGE_ROWS: usize = 8;
const HISTORY_SIDE_SCROLL_STEP: f32 = 24.0;
const MENU_ROW_H: f32 = 44.0;
const COL_H: f32 = 24.0;
const FOOTER_H: f32 = 24.0;
const PANE_GAP: f32 = 12.0;
const DATE_W: f32 = 122.0;
const SIZE_W: f32 = 78.0;
const BINARY_LOAD_CHUNK: usize = 512 * 1024;
const VIEWER_BINARY_LINE_H: f32 = 19.0;
const TEXT_LINE_NUMBER_GAP: f32 = 10.0;
const VIDEO_TRANSPORT_H: f32 = 58.0;
const VIDEO_SEEK_SMALL_SECS: i64 = 5;
const VIDEO_SEEK_LARGE_SECS: i64 = 30;
const PLAYBACK_BAR_H: f32 = 26.0;
const FIND_BAR_H: f32 = 34.0;
const THUMB_GRID_MIN_W: f32 = 160.0;
const THUMB_GRID_GAP: f32 = 12.0;
const THUMB_GRID_PAD: f32 = 14.0;
const THUMB_CELL_H: f32 = 176.0;
const THUMB_PREVIEW_H: f32 = 118.0;
const THUMB_SCROLLBAR_SPACE: f32 = 16.0;
const THUMB_CACHE_LIMIT: usize = 192;
const THUMB_MAX_IN_FLIGHT: usize = 3;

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

    fn pane_label(self) -> &'static str {
        match self {
            Side::Left => "左",
            Side::Right => "右",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HorizontalArrow {
    SwitchTo(Side),
    Parent,
}

/// Plain left/right: move to the pane on that side; at the outer edge, go up.
fn horizontal_arrow_policy(active: Side, direction: Side) -> HorizontalArrow {
    if active == direction {
        HorizontalArrow::Parent
    } else {
        HorizontalArrow::SwitchTo(direction)
    }
}

/// `Shift+O` mirrors the active pane's current path into the other pane
/// without switching which side is active.
fn mirror_pane_target(active: Side, active_path: &Path) -> (Side, PathBuf) {
    (active.other(), active_path.to_path_buf())
}

#[derive(Clone, Debug)]
pub(crate) enum LoadPurpose {
    Initial,
    Navigate { select: Option<PathBuf> },
    Parent { select: Option<PathBuf> },
    Back { select: Option<PathBuf> },
    Forward { select: Option<PathBuf> },
    Refresh,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FunctionKey {
    Help,
    Rename,
    CopyPath,
    CopyFilePath,
    Copy,
    Move,
    NewFolder,
    Delete,
    Pattern,
    Quit,
}

impl FunctionKey {
    /// Display key and label for the bottom strip. Prefer the normal key
    /// binding; keep F keys only for actions without a normal-key equivalent.
    const ALL: [(FunctionKey, &'static str, &'static str); 10] = [
        (FunctionKey::Help, "?", "ヘルプ"),
        (FunctionKey::Rename, "R", "名前変更"),
        (FunctionKey::CopyPath, "F3", "パス"),
        (FunctionKey::CopyFilePath, "F4", "フルパス"),
        (FunctionKey::Copy, "C", "コピー"),
        (FunctionKey::Move, "M", "移動"),
        (FunctionKey::NewFolder, "K", "新規フォルダ"),
        (FunctionKey::Delete, "D", "ゴミ箱"),
        (FunctionKey::Pattern, "F9", "選択"),
        (FunctionKey::Quit, "Q", "終了"),
    ];

    fn tooltip(self) -> Option<&'static str> {
        match self {
            FunctionKey::CopyPath => Some("カレントパス（現在のフォルダ）をコピー (F3)"),
            FunctionKey::CopyFilePath => Some("カーソル位置の項目のフルパスをコピー (F4)"),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FnbarAction {
    Function(FunctionKey),
    History,
    Favorites,
    Places,
    Network,
    Settings,
}

const FNBAR_HINTS: [(&str, &str, FnbarAction); 5] = [
    ("H", "履歴", FnbarAction::History),
    ("J", "登録先", FnbarAction::Favorites),
    ("L", "場所", FnbarAction::Places),
    ("N", "ネットワーク", FnbarAction::Network),
    ("Z", "設定", FnbarAction::Settings),
];

#[derive(Clone, Debug)]
enum PromptKind {
    NewFolder,
    Rename {
        source: PathBuf,
        original_name: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MenuKind {
    Places,
    Favorites,
    History,
    Network,
}

impl MenuKind {
    fn title(self) -> &'static str {
        match self {
            MenuKind::Places => "場所へジャンプ",
            MenuKind::Favorites => "登録先にジャンプ",
            MenuKind::History => "履歴へジャンプ",
            MenuKind::Network => "ネットワークへ移動",
        }
    }

    fn hint(self) -> &'static str {
        match self {
            MenuKind::Places => "ホーム・ルート・ボリュームを選んでください。",
            MenuKind::Favorites => "登録済みのフォルダを選んでください。",
            MenuKind::History => {
                "最近開いたフォルダを選んでください。a-z / 0-9 で絞り込み、← / → で左右の履歴を切替。"
            }
            MenuKind::Network => {
                "保存した接続先、マウント済みのネットワークの場所、または新しい接続先を選んでください。"
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum MenuTarget {
    Location(PathBuf),
    ConnectNetwork,
    ConnectRemote,
    SavedNetwork(String),
    SavedRemote(String),
}

#[derive(Clone, Debug)]
struct MenuEntry {
    label: String,
    hint: String,
    target: MenuTarget,
}

fn swap_favorite_entry(entries: &mut [JumpEntry], index: usize, delta: isize) -> Option<usize> {
    let target = index.checked_add_signed(delta)?;
    if index >= entries.len() || target >= entries.len() || index == target {
        return None;
    }
    entries.swap(index, target);
    Some(target)
}

fn menu_target_action(target: &MenuTarget, side: Side) -> ModalAction {
    match target {
        MenuTarget::Location(path) => ModalAction::GotoLocation(path.clone(), side),
        MenuTarget::ConnectNetwork => ModalAction::OpenNetworkConnect,
        MenuTarget::ConnectRemote => ModalAction::OpenRemoteConnect,
        MenuTarget::SavedNetwork(input) => ModalAction::ConnectNetworkTarget(input.clone()),
        MenuTarget::SavedRemote(input) => ModalAction::ConnectRemoteTarget(input.clone()),
    }
}

const WINDOWS_DRIVE_KEYS: [(Key, u8); 26] = [
    (Key::A, b'A'),
    (Key::B, b'B'),
    (Key::C, b'C'),
    (Key::D, b'D'),
    (Key::E, b'E'),
    (Key::F, b'F'),
    (Key::G, b'G'),
    (Key::H, b'H'),
    (Key::I, b'I'),
    (Key::J, b'J'),
    (Key::K, b'K'),
    (Key::L, b'L'),
    (Key::M, b'M'),
    (Key::N, b'N'),
    (Key::O, b'O'),
    (Key::P, b'P'),
    (Key::Q, b'Q'),
    (Key::R, b'R'),
    (Key::S, b'S'),
    (Key::T, b'T'),
    (Key::U, b'U'),
    (Key::V, b'V'),
    (Key::W, b'W'),
    (Key::X, b'X'),
    (Key::Y, b'Y'),
    (Key::Z, b'Z'),
];

/// Drive letter of an arbitrary Windows path (`D:\work` -> `D`).
fn windows_drive_letter(path: &Path) -> Option<u8> {
    let text = path.to_str()?;
    let bytes = text.strip_prefix("\\\\?\\").unwrap_or(text).as_bytes();
    (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        .then(|| bytes[0].to_ascii_uppercase())
}

/// Drive letter only for a drive root such as `C:\` (not for files below it).
fn windows_drive_root_letter(path: &Path) -> Option<u8> {
    let text = path.to_str()?;
    let bytes = text.strip_prefix("\\\\?\\").unwrap_or(text).as_bytes();
    (bytes.len() == 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/'))
    .then(|| bytes[0].to_ascii_uppercase())
}

fn adjacent_windows_drive(
    drives: &[PathBuf],
    current: Option<u8>,
    forward: bool,
) -> Option<PathBuf> {
    if drives.is_empty() {
        return None;
    }
    let current_index = current.and_then(|letter| {
        drives
            .iter()
            .position(|drive| windows_drive_root_letter(drive) == Some(letter))
    });
    let index = match (current_index, forward) {
        (Some(index), true) => (index + 1) % drives.len(),
        (Some(index), false) => (index + drives.len() - 1) % drives.len(),
        (None, true) => 0,
        (None, false) => drives.len() - 1,
    };
    Some(drives[index].clone())
}

fn windows_drive_menu_index(entries: &[MenuEntry], letter: u8) -> Option<usize> {
    entries.iter().position(|entry| match &entry.target {
        MenuTarget::Location(path) => {
            windows_drive_root_letter(path) == Some(letter.to_ascii_uppercase())
        }
        _ => false,
    })
}

#[derive(Clone, Debug)]
struct MenuModal {
    kind: MenuKind,
    entries: Vec<MenuEntry>,
    selected: usize,
    active_side: Side,
    /// Unfiltered history entries; `entries` holds the filtered view.
    history_all: Vec<MenuEntry>,
    history_filter: String,
    side_scroll_accum: f32,
    side_scroll_lock_until: Option<Instant>,
    /// Last vertical scroll offset of the menu list, used to bring keyboard
    /// selection into view without laying out off-screen rows.
    scroll_y: f32,
    /// Current real folder (only for Favorites), and whether it is registered.
    current: Option<PathBuf>,
    current_registered: bool,
    error: Option<String>,
    /// Start the list scrolled to the top on the next draw.
    scroll_reset: bool,
    /// Bring the current selection into view on the next draw.
    scroll_selected: bool,
}

impl MenuModal {
    fn new(kind: MenuKind, entries: Vec<MenuEntry>, active_side: Side) -> Self {
        Self {
            kind,
            entries,
            selected: 0,
            active_side,
            history_all: Vec::new(),
            history_filter: String::new(),
            side_scroll_accum: 0.0,
            side_scroll_lock_until: None,
            scroll_y: 0.0,
            current: None,
            current_registered: false,
            error: None,
            scroll_reset: true,
            scroll_selected: false,
        }
    }

    fn apply_history_filter(&mut self) {
        if self.kind != MenuKind::History {
            return;
        }
        self.entries = filter_history_entries(&self.history_all, &self.history_filter);
        self.selected = 0;
        self.scroll_reset = true;
        self.scroll_selected = false;
    }
}

fn filter_history_entries(entries: &[MenuEntry], query: &str) -> Vec<MenuEntry> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return entries.to_vec();
    }
    entries
        .iter()
        .filter(|entry| {
            entry.label.to_lowercase().contains(&needle)
                || entry.hint.to_lowercase().contains(&needle)
        })
        .cloned()
        .collect()
}

fn menu_scroll_target_y(
    selected: usize,
    scroll_y: f32,
    view_h: f32,
    reset_scroll: bool,
    follow_selection: bool,
) -> Option<f32> {
    if reset_scroll {
        return Some(0.0);
    }
    if !follow_selection {
        return None;
    }
    let row_top = selected as f32 * MENU_ROW_H;
    let row_bottom = row_top + MENU_ROW_H;
    if row_top < scroll_y {
        Some(row_top)
    } else if row_bottom > scroll_y + view_h {
        Some(row_bottom - view_h)
    } else {
        None
    }
    .map(|target| target.max(0.0))
}

const SORT_KEYS: [SortKey; 3] = [SortKey::Name, SortKey::Size, SortKey::Modified];

fn sort_key_label(key: SortKey) -> &'static str {
    match key {
        SortKey::Name => "名前",
        SortKey::Size => "サイズ",
        SortKey::Modified => "更新日時",
    }
}

fn sort_key_description(key: SortKey) -> &'static str {
    match key {
        SortKey::Name => "ファイル名（自然順）",
        SortKey::Size => "ファイルサイズ",
        SortKey::Modified => "新しい / 古い順",
    }
}

fn sort_key_shortcut(key: SortKey) -> &'static str {
    match key {
        SortKey::Name => "F",
        SortKey::Size => "S",
        SortKey::Modified => "T",
    }
}

#[derive(Clone, Debug)]
struct SortModal {
    side: Side,
    key: SortKey,
    descending: bool,
}

impl SortModal {
    fn spec(&self) -> SortSpec {
        SortSpec::new(self.key, self.descending)
    }

    fn move_selection(&mut self, delta: isize) {
        let current = SORT_KEYS
            .iter()
            .position(|key| *key == self.key)
            .unwrap_or(0) as isize;
        let next = (current + delta).rem_euclid(SORT_KEYS.len() as isize) as usize;
        self.key = SORT_KEYS[next];
    }

    fn set_direction(&mut self, descending: bool) {
        self.descending = descending;
    }
}

#[derive(Clone)]
struct ViewerImage {
    texture: eframe::egui::TextureHandle,
    width: usize,
    height: usize,
    file_size: u64,
    format: String,
    exif: ImageExif,
}

#[derive(Clone)]
struct PdfViewer {
    texture: eframe::egui::TextureHandle,
    width: usize,
    height: usize,
    page_index: usize,
    page_count: usize,
    file_size: u64,
    data: Arc<Vec<u8>>,
    pending: Option<PdfPageRequest>,
    error: Option<String>,
    search_text: Option<Arc<Vec<fs::PdfTextPage>>>,
}

#[derive(Clone, Copy, Debug)]
struct PdfPageRequest {
    request_id: u64,
    page_index: usize,
}

#[derive(Clone)]
struct ViewerVideo {
    info: crate::video::VideoInfo,
    texture: Option<egui::TextureHandle>,
    position: Duration,
    paused: bool,
    finished: bool,
    /// Progress-bar drag preview; committed to a real seek on release.
    scrub: Option<Duration>,
}

struct ViewerVideoPlayback {
    request_id: u64,
    decoder: crate::video::VideoDecoder,
    /// File time corresponding to decoded frame index 0.
    start_offset: Duration,
    paused: bool,
}

struct ViewerVideoAudio {
    fade_out: Option<Arc<AtomicBool>>,
    /// Owned directly so a paused/seeked stream can never signal a reaped
    /// process; `try_wait` polls for natural exit on the UI thread.
    child: Option<std::process::Child>,
}

#[derive(Clone)]
struct ViewerBinary {
    /// First byte displayed at the top of the page (always a multiple of 16).
    offset: u64,
    window_start: u64,
    bytes: Vec<u8>,
    size: u64,
    loading: bool,
    error: Option<String>,
    wheel_accum: f32,
}

impl ViewerBinary {
    fn new(preview: BinaryPreview) -> Self {
        Self {
            offset: 0,
            window_start: 0,
            bytes: preview.bytes,
            size: preview.size,
            loading: false,
            error: None,
            wheel_accum: 0.0,
        }
    }

    fn covers(&self, needed: u64) -> bool {
        self.offset >= self.window_start
            && self.offset.saturating_add(needed)
                <= self.window_start.saturating_add(self.bytes.len() as u64)
    }

    /// Bytes available at the current top offset, capped to the visible lines.
    fn visible_bytes(&self, lines: usize) -> Option<&[u8]> {
        let relative = usize::try_from(self.offset.checked_sub(self.window_start)?).ok()?;
        let available = self.bytes.len().checked_sub(relative)?;
        let take = available.min(lines.saturating_mul(16));
        (take > 0).then_some(&self.bytes[relative..relative + take])
    }
}

fn binary_visible_lines(view_height: f32) -> usize {
    (((view_height - 4.0).max(0.0)) / VIEWER_BINARY_LINE_H)
        .floor()
        .max(1.0) as usize
}

fn binary_max_offset(size: u64, lines: usize) -> u64 {
    let total_lines = size.div_ceil(16);
    total_lines.saturating_sub(lines as u64).saturating_mul(16)
}

fn binary_needed_bytes(offset: u64, lines: usize, size: u64) -> u64 {
    (lines as u64)
        .saturating_mul(16)
        .min(size.saturating_sub(offset))
}

#[derive(Clone)]
enum ViewerContent {
    Loading,
    Failed(String),
    Text(TextPreview),
    Binary(ViewerBinary),
    Image(ViewerImage),
    Pdf(PdfViewer),
    Video(ViewerVideo),
}

#[derive(Clone, Copy, Debug)]
struct TextSearchMatch {
    line: usize,
}

#[derive(Clone, Debug, PartialEq)]
struct PdfSearchMatch {
    page_index: usize,
    boxes: Vec<[f32; 4]>,
}

#[derive(Clone, Debug, Default)]
struct ViewerSearch {
    open: bool,
    query: String,
    focus: bool,
    status: Option<String>,
    error: bool,
    seq: u64,
    searching: bool,
    text_query: String,
    text_matches: Vec<TextSearchMatch>,
    text_current: Option<usize>,
    binary_query: String,
    binary_last_match: Option<u64>,
    pdf_query: String,
    pdf_matches: Vec<PdfSearchMatch>,
    pdf_current: Option<usize>,
    pdf_forward: bool,
}

#[derive(Clone)]
struct ViewerState {
    path: PathBuf,
    /// Original remote location when the local `path` is a temporary scp cache.
    source_path: Option<PathBuf>,
    name: String,
    request_id: u64,
    content: ViewerContent,
    search: Box<ViewerSearch>,
    /// Text content with colored line numbers, laid out for the current width.
    text_galley: Option<Arc<egui::text::Galley>>,
    wrap_text: bool,
    /// `None` when `text_galley` is the unwrapped layout; otherwise the width
    /// used to build a wrapped layout.
    text_job_width: Option<f32>,
    /// Top y-offset of each source line in the current text layout.
    text_line_starts: Vec<f32>,
    /// Render supported Markdown files with CommonMark instead of source text.
    markdown_preview: bool,
    markdown_cache: Rc<RefCell<egui_commonmark::CommonMarkCache>>,
    exif_open: bool,
    scroll_x: f32,
    scroll_y: f32,
    max_scroll_x: f32,
    max_scroll_y: f32,
    scroll_dirty: bool,
    scroll_to_bottom: bool,
    fit: bool,
    zoom: f32,
    fit_scale: f32,
    /// Clockwise quarter turns applied to the current image in the viewer.
    image_rotation: u8,
    view_width: f32,
    view_height: f32,
}

impl ViewerState {
    /// Point the viewer at the next file without clearing the currently
    /// displayed content. The old image stays on screen until the matching
    /// `ViewerReady` arrives and replaces it in one step.
    fn begin_replacement(
        &mut self,
        path: PathBuf,
        name: String,
        request_id: u64,
        source_path: Option<PathBuf>,
    ) {
        self.path = path;
        self.name = name;
        self.request_id = request_id;
        self.source_path = source_path;
    }

    fn fit_base(&self) -> f32 {
        if self.fit_scale > 0.001 {
            self.fit_scale
        } else {
            1.0
        }
    }

    fn markdown_preview_available(&self) -> bool {
        is_markdown_name(&self.name) && matches!(self.content, ViewerContent::Text(_))
    }

    fn markdown_preview_active(&self) -> bool {
        self.markdown_preview && self.markdown_preview_available()
    }

    fn toggle_markdown_preview(&mut self) {
        if !self.markdown_preview_available() {
            return;
        }
        self.markdown_preview = !self.markdown_preview;
        self.search.open = false;
        self.search.focus = false;
        self.scroll_x = 0.0;
        self.scroll_y = 0.0;
        self.scroll_to_bottom = false;
        self.scroll_dirty = true;
    }

    fn zoom_in(&mut self) {
        if self.fit {
            self.fit = false;
            self.zoom = (self.fit_base() * 1.25).clamp(0.05, 16.0);
            self.scroll_x = 0.0;
            self.scroll_y = 0.0;
        } else {
            self.zoom = (self.zoom * 1.25).clamp(0.05, 16.0);
        }
        self.scroll_dirty = true;
    }

    fn zoom_out(&mut self) {
        if self.fit {
            self.fit = false;
            self.zoom = (self.fit_base() / 1.25).clamp(0.05, 16.0);
            self.scroll_x = 0.0;
            self.scroll_y = 0.0;
        } else {
            self.zoom = (self.zoom / 1.25).clamp(0.05, 16.0);
        }
        self.scroll_dirty = true;
    }

    fn rotate_image(&mut self, clockwise: bool) {
        let (width, height) = match &self.content {
            ViewerContent::Image(image) => (image.width as f32, image.height as f32),
            ViewerContent::Pdf(pdf) => (pdf.width as f32, pdf.height as f32),
            ViewerContent::Video(_) => (
                crate::video::FRAME_WIDTH as f32,
                crate::video::FRAME_HEIGHT as f32,
            ),
            _ => return,
        };
        let old_size = oriented_image_size(width, height, self.image_rotation);
        let view_width = (old_size.x * self.zoom - self.max_scroll_x).max(0.0);
        let view_height = (old_size.y * self.zoom - self.max_scroll_y).max(0.0);
        self.image_rotation = if clockwise {
            (self.image_rotation + 1) % 4
        } else {
            (self.image_rotation + 3) % 4
        };
        self.fit_scale = 0.0;
        if self.fit {
            self.scroll_x = 0.0;
            self.scroll_y = 0.0;
        } else {
            let new_size = oriented_image_size(width, height, self.image_rotation);
            self.max_scroll_x = (new_size.x * self.zoom - view_width).max(0.0);
            self.max_scroll_y = (new_size.y * self.zoom - view_height).max(0.0);
            self.scroll_x = self.max_scroll_x * 0.5;
            self.scroll_y = self.max_scroll_y * 0.5;
        }
        self.scroll_dirty = true;
    }

    /// Scroll by a delta, clamped to the content bounds. Returns true when the
    /// scroll position actually changed so keys at an edge do not redraw/bounce.
    fn scroll_by(&mut self, dx: f32, dy: f32) -> bool {
        let next_x = (self.scroll_x + dx).clamp(0.0, self.max_scroll_x.max(0.0));
        let next_y = (self.scroll_y + dy).clamp(0.0, self.max_scroll_y.max(0.0));
        let moved = (next_x - self.scroll_x).abs() > 0.01 || (next_y - self.scroll_y).abs() > 0.01;
        if moved {
            self.scroll_x = next_x;
            self.scroll_y = next_y;
            self.scroll_dirty = true;
        }
        moved
    }

    fn set_fit(&mut self) {
        self.fit = true;
        self.scroll_x = 0.0;
        self.scroll_y = 0.0;
        self.scroll_dirty = true;
    }

    fn set_actual(&mut self) {
        self.fit = false;
        self.zoom = 1.0;
        self.scroll_x = 0.0;
        self.scroll_y = 0.0;
        self.scroll_dirty = true;
    }

    fn zoom_label(&self) -> String {
        if self.fit {
            if self.fit_scale > 0.0 {
                format!("Fit {:.0}%", self.fit_scale * 100.0)
            } else {
                "Fit".to_owned()
            }
        } else {
            format!("{:.0}%", self.zoom * 100.0)
        }
    }
}

#[derive(Clone)]
struct CommandInputState {
    command: String,
    cwd: PathBuf,
    target: PathBuf,
    target_name: String,
    target_is_dir: bool,
    append_target: bool,
    error: Option<String>,
    focus: bool,
}

#[derive(Clone)]
struct CommandOutputState {
    command: String,
    cwd: PathBuf,
    output: String,
    status: String,
    success: bool,
    cancelled: bool,
    truncated: bool,
    running: bool,
    scroll_y: f32,
    scroll_dirty: bool,
    max_scroll_y: f32,
}

#[derive(Clone)]
struct CommandJob {
    id: u64,
    cancel: Arc<AtomicBool>,
    cancel_requested: bool,
}

struct FilenameSearch {
    side: Side,
    query: String,
    previous_filter: String,
    previous_cursor: Option<PathBuf>,
}

struct AudioPlayback {
    id: u64,
    /// Metadata title when available, otherwise the file name.
    title: String,
    artist: String,
    duration: Option<Duration>,
    path: PathBuf,
    queue: Vec<PathBuf>,
    queue_index: usize,
    player: String,
    /// Start instant of the current running segment.
    started: Instant,
    /// Playback position at the start of the current running segment.
    position_base: Duration,
    /// Frozen playback position while paused; no player process runs then.
    paused_at: Option<Duration>,
    cancel: Arc<AtomicBool>,
    fade_out: Option<Arc<AtomicBool>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl AudioPlayback {
    fn position(&self) -> Duration {
        audio_playback_position(self.position_base, self.started.elapsed(), self.paused_at)
    }

    fn is_paused(&self) -> bool {
        self.paused_at.is_some()
    }

    /// Path shown in the pane for the current track. Remote audio plays from
    /// a temporary local download, but its pane entry is the queue's remote
    /// path, which is also where "再生中の曲へ" should navigate.
    fn source_path(&self) -> &Path {
        self.queue
            .get(self.queue_index)
            .map_or(self.path.as_path(), PathBuf::as_path)
    }
}

struct AudioProcess {
    id: u64,
    player: String,
    cancel: Arc<AtomicBool>,
    fade_out: Option<Arc<AtomicBool>>,
    handle: thread::JoinHandle<()>,
}

enum AudioBackendStart {
    Managed(AudioProcess),
    Detached { player: String },
}

enum ThumbnailState {
    Ready {
        texture: egui::TextureHandle,
        width: u32,
        height: u32,
    },
    Failed,
}

struct ThumbnailCacheEntry {
    state: ThumbnailState,
    last_used: u64,
}

struct ThumbnailDrawState<'a> {
    cache: &'a HashMap<PathBuf, ThumbnailCacheEntry>,
    requests: Vec<PathBuf>,
    columns: usize,
}

#[derive(Clone)]
enum Modal {
    Help {
        scroll_y: f32,
        scroll_dirty: bool,
        scroll_to_bottom: bool,
    },
    Settings,
    Menu(MenuModal),
    Sort(SortModal),
    Jump {
        input: String,
        error: Option<String>,
        focus: bool,
    },
    NetworkConnect {
        input: String,
        error: Option<String>,
        focus: bool,
    },
    RemoteConnect {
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
    FileMask {
        side: Side,
        input: String,
        error: Option<String>,
        focus: bool,
    },
    ArchiveCreate {
        format: archive::CompressionFormat,
        name: String,
        dest: PathBuf,
        origin: Side,
        targets: Vec<PathBuf>,
        error: Option<String>,
        focus: bool,
    },
    ArchiveProgress {
        format: archive::CompressionFormat,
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
    Viewer(ViewerState),
    Editor {
        path: PathBuf,
        original: String,
        text: String,
        error: Option<String>,
        focus: bool,
    },
    ConfirmDelete {
        paths: Vec<PathBuf>,
        direct: bool,
    },
    ConfirmQuit,
    Alert {
        title: String,
        message: String,
    },
    Plugins,
    CommandInput(Box<CommandInputState>),
    CommandOutput(Box<CommandOutputState>),
}

impl Modal {
    fn title(&self) -> String {
        match self {
            Modal::Help { .. } => "ヘルプ / ショートカット".to_owned(),
            Modal::Settings => "設定".to_owned(),
            Modal::Menu(menu) => match menu.kind {
                MenuKind::History => {
                    format!("履歴へジャンプ（{}ペイン）", menu.active_side.pane_label())
                }
                _ => menu.kind.title().to_owned(),
            },
            Modal::Sort(_) => "ソート".to_owned(),
            Modal::Jump { .. } => "パスを入力".to_owned(),
            Modal::NetworkConnect { .. } => "ネットワークに接続".to_owned(),
            Modal::RemoteConnect { .. } => "SSH / SCP に接続".to_owned(),
            Modal::Prompt { kind, .. } => match kind {
                PromptKind::NewFolder => "新しいフォルダ".to_owned(),
                PromptKind::Rename { .. } => "名前を変更".to_owned(),
            },
            Modal::Pattern { .. } => "パターンで選択".to_owned(),
            Modal::FileMask { side, .. } => {
                format!("ファイルマスク（{}ペイン）", side.pane_label())
            }
            Modal::ArchiveCreate { .. } => "アーカイブを作成".to_owned(),
            Modal::ArchiveProgress { format } => format!("{}…", format.verb()),
            Modal::Conflict { op, .. } => match op {
                TransferOp::Copy => "同名の項目があります（コピー）".to_owned(),
                TransferOp::Move => "同名の項目があります（移動）".to_owned(),
            },
            Modal::Progress { op } => format!("{}…", op.gerund()),
            Modal::Viewer(viewer) => format!("閲覧: {}", viewer.name),
            Modal::Editor {
                path,
                original,
                text,
                ..
            } => {
                let dirty = if text != original { " *" } else { "" };
                format!("編集: {}{}", display_name(path), dirty)
            }
            Modal::ConfirmDelete { paths, direct } => {
                if *direct {
                    format!("{} 件を完全に削除", paths.len())
                } else {
                    format!("{} 件をゴミ箱へ移動", paths.len())
                }
            }
            Modal::ConfirmQuit => "終了しますか？".to_owned(),
            Modal::Alert { title, .. } => title.clone(),
            Modal::Plugins => "プラグイン".to_owned(),
            Modal::CommandInput(_) => "コマンドを実行".to_owned(),
            Modal::CommandOutput(state) => {
                if state.running {
                    "コマンドを実行中".to_owned()
                } else {
                    "コマンド実行結果".to_owned()
                }
            }
        }
    }

    fn width(&self) -> f32 {
        match self {
            Modal::Help { .. } => 740.0,
            Modal::Settings => 600.0,
            Modal::Menu(menu) if menu.kind == MenuKind::History => 900.0,
            Modal::Menu(_) => 640.0,
            Modal::Sort(_) => 560.0,
            Modal::Jump { .. } => 650.0,
            Modal::NetworkConnect { .. } => 650.0,
            Modal::RemoteConnect { .. } => 650.0,
            Modal::Prompt { .. } => 470.0,
            Modal::Pattern { .. } => 520.0,
            Modal::FileMask { .. } => 620.0,
            Modal::ArchiveCreate { .. } => 620.0,
            Modal::ArchiveProgress { .. } => 560.0,
            Modal::Conflict { .. } => 550.0,
            Modal::Progress { .. } => 560.0,
            Modal::Viewer(_) => 1040.0,
            Modal::Editor { .. } => 900.0,
            Modal::ConfirmDelete { .. } => 520.0,
            Modal::ConfirmQuit => 420.0,
            Modal::Alert { .. } => 540.0,
            Modal::Plugins => 760.0,
            Modal::CommandInput(_) => 700.0,
            Modal::CommandOutput(_) => 900.0,
        }
    }

    fn dismissible(&self) -> bool {
        !matches!(
            self,
            Modal::Progress { .. } | Modal::ArchiveProgress { .. } | Modal::CommandOutput(_)
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ModalAction {
    Close,
    SubmitJump,
    SubmitPrompt,
    SubmitPattern,
    SubmitFileMask,
    ClearFileMask,
    SubmitArchive,
    SetArchiveFormat(archive::CompressionFormat),
    CancelArchive,
    SubmitCommand,
    CancelCommand,
    ToggleCommandAppend,
    SubmitNetwork,
    OpenNetworkConnect,
    SubmitRemoteConnect,
    OpenRemoteConnect,
    ConnectNetworkTarget(String),
    ConnectRemoteTarget(String),
    ReloadPlugins,
    OpenPluginsFolder,
    StopAudio,
    GotoPlayingTrack,
    ToggleAudioLoop,
    ToggleAudioPause,
    ClearMarks,
    EditorSave,
    EditorDiscard,
    ConflictOverwrite,
    ConflictSkip,
    ConflictCancel,
    CancelTransfer,
    LoadViewerMore,
    ToggleViewerVideoPause,
    SeekViewerVideo(Duration),
    SetTheme(ThemeName),
    ToggleHidden,
    ToggleScanlines,
    ToggleKeyHints,
    SetFilerFontSize(FilerFontSize),
    ApplyExternalEditorPath,
    UseBuiltinEditor,
    UseExternalEditorPreset(EditorPreset),
    GotoLocation(PathBuf, Side),
    ToggleFavorite,
    MoveFavorite { index: usize, delta: isize },
    ApplySort { side: Side, sort: SortSpec },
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
struct RemoteArchivePending {
    request_id: u64,
    side: Side,
    remote_path: PathBuf,
    cache_path: PathBuf,
    name: String,
}

#[derive(Clone, Debug)]
struct RemoteAudioPending {
    request_id: u64,
    cache_path: PathBuf,
    name: String,
    queue: Vec<PathBuf>,
    queue_index: usize,
    announce: bool,
}

#[derive(Clone, Debug)]
struct ArchiveJob {
    id: u64,
    origin: Side,
    output: PathBuf,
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
    ArchiveProgress {
        job_id: u64,
        progress: TransferProgress,
    },
    ArchiveDone {
        job_id: u64,
        result: Result<archive::ArchiveOutcome, String>,
    },
    CommandDone {
        job_id: u64,
        result: Result<shell::CommandResult, String>,
    },
    AudioDone {
        id: u64,
        result: Result<bool, String>,
    },
    DeleteDone {
        side: Option<Side>,
        direct: bool,
        results: Vec<(PathBuf, Result<(), String>)>,
    },
    ViewerReady {
        request_id: u64,
        result: Result<Preview, String>,
    },
    PdfPageReady {
        request_id: u64,
        page_index: usize,
        result: Result<fs::PdfPagePreview, String>,
    },
    ViewerPdfTextReady {
        request_id: u64,
        seq: u64,
        result: Result<Vec<fs::PdfTextPage>, String>,
    },
    RemoteArchiveReady {
        request_id: u64,
        result: Result<(), String>,
    },
    RemoteAudioReady {
        request_id: u64,
        result: Result<(), String>,
    },
    ViewerBinaryChunk {
        request_id: u64,
        offset: u64,
        result: Result<fs::BinaryChunk, String>,
    },
    ViewerBinarySearch {
        request_id: u64,
        seq: u64,
        result: Result<Option<u64>, String>,
    },
    ThumbnailReady {
        generation: u64,
        path: PathBuf,
        result: Result<fs::ImageThumbnail, String>,
    },
    NetworkDone {
        request_id: u64,
        result: Result<fs::NetworkConnection, String>,
    },
    #[cfg(target_os = "macos")]
    Menu(String),
}

// ---------------------------------------------------------------------------
// Pane model
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct FileMask {
    raw: String,
    patterns: Vec<String>,
}

impl FileMask {
    fn is_all(&self) -> bool {
        self.patterns.is_empty()
    }

    fn matches(&self, name: &str) -> bool {
        self.patterns
            .iter()
            .any(|pattern| glob_match_ci(pattern, name))
    }
}

#[derive(Clone, Copy, Debug)]
struct ListPosition {
    cursor: usize,
    scroll_offset: f32,
}

struct Pane {
    path: PathBuf,
    parent: Option<PathBuf>,
    entries: Vec<Entry>,
    rows: Vec<Entry>,
    cursor: usize,
    marked: HashSet<PathBuf>,
    sort: SortSpec,
    /// Per-pane display filter set with `:`; directories are always visible.
    mask: FileMask,
    /// Transient case-insensitive filename filter from `F` search.
    name_filter: String,
    disk: Option<DiskInfo>,
    loading: bool,
    loaded: bool,
    error: Option<String>,
    seq: u64,
    scroll_offset: f32,
    scroll_to_cursor: bool,
    last_list_height: f32,
    last_visible_rows: usize,
    /// Most-recent-first locations visited in this pane (`H`).
    history: Vec<PathBuf>,
    /// Last list position for each directory left from this pane.
    positions: HashMap<PathBuf, ListPosition>,
    /// ALT+Left / ALT+Right navigation stacks.
    back_stack: Vec<PathBuf>,
    forward_stack: Vec<PathBuf>,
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
            mask: FileMask::default(),
            name_filter: String::new(),
            disk: None,
            loading: false,
            loaded: false,
            error: None,
            seq: 0,
            scroll_offset: 0.0,
            scroll_to_cursor: false,
            last_list_height: 0.0,
            last_visible_rows: 12,
            history: Vec::new(),
            positions: HashMap::new(),
            back_stack: Vec::new(),
            forward_stack: Vec::new(),
        }
    }

    fn current(&self) -> Option<&Entry> {
        self.rows.get(self.cursor)
    }

    fn current_real(&self) -> Option<&Entry> {
        self.current().filter(|e| !e.is_parent())
    }

    fn remember_position(&mut self) {
        self.positions.insert(
            self.path.clone(),
            ListPosition {
                cursor: self.cursor,
                scroll_offset: self.scroll_offset,
            },
        );
        if self.positions.len() > HISTORY_LIMIT {
            let history = &self.history;
            self.positions.retain(|path, _| history.contains(path));
        }
    }

    fn first_real_index(&self) -> Option<usize> {
        self.rows.iter().position(|e| !e.is_parent())
    }

    fn real_count(&self) -> usize {
        self.rows.iter().filter(|e| !e.is_parent()).count()
    }

    fn has_history(&self) -> bool {
        self.history.iter().any(|path| path != &self.path)
    }

    /// One-based position of the cursor among real items, and the item count.
    /// The parent (`..`) row is not counted; when it is selected, position is 0.
    fn cursor_position(&self) -> (usize, usize) {
        let total = self.real_count();
        let Some(current) = self.rows.get(self.cursor) else {
            return (0, total);
        };
        if current.is_parent() {
            return (0, total);
        }
        let position = self.rows[..=self.cursor]
            .iter()
            .filter(|entry| !entry.is_parent())
            .count();
        (position, total)
    }

    fn marked_count(&self) -> usize {
        self.rows
            .iter()
            .filter(|e| !e.is_parent() && self.marked.contains(&e.path))
            .count()
    }

    /// Total size of marked entries that have a known file size. Directories
    /// have no stored size, so their contents are not included.
    fn marked_size(&self) -> u64 {
        self.rows
            .iter()
            .filter(|e| !e.is_parent() && self.marked.contains(&e.path))
            .filter_map(|e| e.size)
            .fold(0u64, u64::saturating_add)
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

    fn move_grid_horizontal(&mut self, delta: isize) {
        if self.rows.is_empty() {
            return;
        }
        let last = self.rows.len() - 1;
        let next = (self.cursor as isize + delta).clamp(0, last as isize) as usize;
        if next != self.cursor {
            self.cursor = next;
            self.scroll_to_cursor = true;
        }
    }

    fn move_grid_row(&mut self, delta: isize, columns: usize) {
        if self.rows.is_empty() {
            return;
        }
        let columns = columns.max(1);
        let last = self.rows.len() - 1;
        let column = self.cursor % columns;
        let row = self.cursor / columns;
        let max_row = last / columns;
        let next_row = (row as isize + delta).clamp(0, max_row as isize) as usize;
        let next = (next_row * columns + column).min(last);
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

    fn visible_rows(&self, show_hidden: bool) -> Vec<Entry> {
        let mut rows = build_rows(
            &self.entries,
            self.parent.as_deref(),
            self.sort,
            show_hidden,
        );
        if !self.mask.is_all() {
            rows.retain(|entry| {
                entry.is_parent() || entry.is_dir_like() || self.mask.matches(&entry.name)
            });
        }
        if !self.name_filter.is_empty() {
            let needle = self.name_filter.to_lowercase();
            rows.retain(|entry| entry.is_parent() || entry.name.to_lowercase().contains(&needle));
        }
        rows
    }

    /// Rebuild rows after a live filename-filter change. Unlike a persistent
    /// mask, marks survive while their entries are temporarily hidden.
    fn apply_name_filter(&mut self, show_hidden: bool) {
        let old_real = self
            .current()
            .filter(|entry| !entry.is_parent())
            .map(|entry| entry.path.clone());
        let old_path = self.current().map(|entry| entry.path.clone());
        let old_index = self.cursor;
        self.rows = self.visible_rows(show_hidden);
        let filter_active = !self.name_filter.is_empty();
        let new_cursor = old_real
            .as_deref()
            .and_then(|path| self.rows.iter().position(|entry| entry.path == path))
            .or_else(|| {
                if filter_active {
                    self.first_real_index()
                } else {
                    old_path
                        .as_deref()
                        .and_then(|path| self.rows.iter().position(|entry| entry.path == path))
                }
            })
            .unwrap_or_else(|| old_index.min(self.rows.len().saturating_sub(1)));
        self.cursor = new_cursor;
        self.scroll_to_cursor = true;
    }

    fn set_file_mask(&mut self, mask: FileMask, show_hidden: bool) {
        self.mask = mask;
        self.rebuild_rows(show_hidden, None, None);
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
        self.rows = self.visible_rows(show_hidden);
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
        if !matches!(purpose, LoadPurpose::Refresh) {
            self.name_filter.clear();
        }
        self.path = listing.path;
        self.parent = listing.parent;
        self.entries = listing.entries;
        self.disk = listing.disk;
        self.rows = self.visible_rows(show_hidden);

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
            LoadPurpose::Navigate { select }
            | LoadPurpose::Back { select }
            | LoadPurpose::Forward { select } => {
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
            LoadPurpose::Parent { select } => {
                self.marked.clear();
                if let Some(position) = self.positions.get(&self.path).copied() {
                    self.cursor = position.cursor.min(self.rows.len().saturating_sub(1));
                    self.scroll_offset = position.scroll_offset;
                } else {
                    self.cursor = select
                        .as_ref()
                        .and_then(|path| self.rows.iter().position(|entry| &entry.path == path))
                        .or_else(|| self.first_real_index())
                        .unwrap_or(0);
                    self.scroll_offset = 0.0;
                }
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

    fn mark_current_and_move(&mut self, delta: isize) {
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
        let next = self.cursor as isize + delta;
        if next >= 0 && (next as usize) < self.rows.len() {
            self.cursor = next as usize;
            self.scroll_to_cursor = true;
        }
    }

    /// AFX's `A`: invert marks of files. `Shift+A` also includes directories.
    fn invert_marks(&mut self, include_dirs: bool) {
        for index in 0..self.rows.len() {
            let entry = &self.rows[index];
            if entry.is_parent() || (!include_dirs && entry.is_dir_like()) {
                continue;
            }
            let path = entry.path.clone();
            if !self.marked.remove(&path) {
                self.marked.insert(path);
            }
        }
    }

    fn note_visit(&mut self, path: &Path) {
        self.history.retain(|entry| entry != path);
        self.history.insert(0, path.to_path_buf());
        self.history.truncate(HISTORY_LIMIT);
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
    show_key_hints: bool,
    filer_font_size: FilerFontSize,
    config: Config,
    modal: Option<Modal>,
    toast: Option<Toast>,
    active_job: Option<ActiveJob>,
    transfer_progress: Option<TransferProgress>,
    archive_job: Option<ArchiveJob>,
    archive_progress: Option<TransferProgress>,
    command_job: Option<CommandJob>,
    plugins: plugin::PluginStore,
    audio_playback: Option<AudioPlayback>,
    audio_loop_one: bool,
    viewer_video: Option<ViewerVideoPlayback>,
    viewer_video_audio: Option<ViewerVideoAudio>,
    filename_search: Option<FilenameSearch>,
    filer_fullscreen: bool,
    viewer_fullscreen: bool,
    next_job_id: u64,
    viewer_seq: u64,
    network_seq: u64,
    connecting_remote: Option<(Side, u64, String)>,
    pending_network_input: Option<String>,
    webdav_mounts: Vec<fs::WebdavMount>,
    remote_cache_dir: Option<PathBuf>,
    remote_cache_counter: u64,
    remote_archive_seq: u64,
    remote_archive_pending: Option<RemoteArchivePending>,
    remote_audio_seq: u64,
    remote_audio_pending: Option<RemoteAudioPending>,
    pending_delete: bool,
    fs_refresh_due: [Option<Instant>; 2],
    watchers: [Option<RecommendedWatcher>; 2],
    watched_paths: [Option<PathBuf>; 2],
    pending_focus: Option<(Side, PathBuf)>,
    type_buffer: String,
    type_buffer_at: Option<Instant>,
    settings_editor_input: String,
    settings_editor_error: Option<String>,
    context_menu: Option<ContextMenuState>,
    pane_rects: [Rect; 2],
    thumbnail_view: bool,
    thumbnail_cache: HashMap<PathBuf, ThumbnailCacheEntry>,
    thumbnail_pending: HashSet<PathBuf>,
    thumbnail_generation: u64,
    thumbnail_clock: u64,
    thumbnail_columns: usize,
    #[cfg(target_os = "macos")]
    _menu: Option<muda::Menu>,
}

impl SpearmintApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        theme::install_fonts(&cc.egui_ctx);
        let mut config = config::load_config();
        config.saved_network_targets =
            normalize_saved_network_targets(std::mem::take(&mut config.saved_network_targets));
        config.saved_remote_targets =
            normalize_saved_remote_targets(std::mem::take(&mut config.saved_remote_targets));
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
        let plugins = plugin::PluginStore::load();
        let plugin_errors = plugins.errors.len();
        let (tx, rx) = mpsc::channel();
        let audio_loop_one = config.audio_loop_one;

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
            show_key_hints: config.show_key_hints,
            filer_font_size: config.filer_font_size,
            config,
            modal: None,
            toast: None,
            active_job: None,
            transfer_progress: None,
            archive_job: None,
            archive_progress: None,
            command_job: None,
            plugins,
            audio_playback: None,
            audio_loop_one,
            viewer_video: None,
            viewer_video_audio: None,
            filename_search: None,
            filer_fullscreen: false,
            viewer_fullscreen: false,
            next_job_id: 1,
            viewer_seq: 0,
            network_seq: 0,
            connecting_remote: None,
            pending_network_input: None,
            webdav_mounts: Vec::new(),
            remote_cache_dir: None,
            remote_cache_counter: 0,
            remote_archive_seq: 0,
            remote_archive_pending: None,
            remote_audio_seq: 0,
            remote_audio_pending: None,
            pending_delete: false,
            fs_refresh_due: [None, None],
            watchers: [None, None],
            watched_paths: [None, None],
            pending_focus: None,
            type_buffer: String::new(),
            type_buffer_at: None,
            settings_editor_input: String::new(),
            settings_editor_error: None,
            context_menu: None,
            pane_rects: [
                Rect::from_min_size(Pos2::ZERO, Vec2::new(500.0, 500.0)),
                Rect::from_min_size(Pos2::new(512.0, 0.0), Vec2::new(500.0, 500.0)),
            ],
            thumbnail_view: false,
            thumbnail_cache: HashMap::new(),
            thumbnail_pending: HashSet::new(),
            thumbnail_generation: 0,
            thumbnail_clock: 0,
            thumbnail_columns: 5,
            #[cfg(target_os = "macos")]
            _menu: None,
        };
        let left_mask = file_mask_from_input(&app.config.file_mask_left).unwrap_or_default();
        let right_mask = file_mask_from_input(&app.config.file_mask_right).unwrap_or_default();
        app.left.mask = left_mask;
        app.right.mask = right_mask;
        let left_history = history_from_config(&app.config.history_left);
        let right_history = history_from_config(&app.config.history_right);
        let left_back = paths_from_config(&app.config.back_left);
        let right_back = paths_from_config(&app.config.back_right);
        let left_forward = paths_from_config(&app.config.forward_left);
        let right_forward = paths_from_config(&app.config.forward_right);
        app.left.history = left_history;
        app.right.history = right_history;
        app.left.back_stack = left_back;
        app.right.back_stack = right_back;
        app.left.forward_stack = left_forward;
        app.right.forward_stack = right_forward;
        app.request_listing(Side::Left, left_path, LoadPurpose::Initial);
        app.request_listing(Side::Right, right_path, LoadPurpose::Initial);
        if plugin_errors > 0 {
            app.show_toast(
                format!("プラグイン定義に {plugin_errors} 件のエラーがあります（Shift+P）"),
                true,
            );
        }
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
        if self.thumbnail_view && remote::is_remote(&path) {
            self.thumbnail_view = false;
            self.invalidate_thumbnails();
        }
        {
            let pane = self.pane_mut(side);
            if !matches!(purpose, LoadPurpose::Refresh | LoadPurpose::Initial) {
                pane.remember_position();
            }
            pane.seq += 1;
            pane.loading = true;
            if matches!(purpose, LoadPurpose::Initial) {
                pane.loaded = false;
                pane.error = None;
            }
            if matches!(
                purpose,
                LoadPurpose::Navigate { .. }
                    | LoadPurpose::Parent { .. }
                    | LoadPurpose::Back { .. }
                    | LoadPurpose::Forward { .. }
                    | LoadPurpose::Initial
            ) && self.pending_focus.as_ref().is_some_and(|(s, _)| *s == side)
            {
                self.pending_focus = None;
            }
        }
        let seq = self.pane(side).seq;
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let display_path = path.clone();
        thread::spawn(move || {
            let result = if remote::is_remote(&display_path) {
                remote::list_dir(&display_path)
            } else {
                fs::list_dir(&display_path)
            };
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
        if self
            .filename_search
            .as_ref()
            .is_some_and(|search| search.side == side)
        {
            self.filename_search = None;
        }
        if self.pane(side).path == path && select.is_none() && self.pane(side).loaded {
            self.refresh_pane(side);
            return;
        }
        self.request_listing(side, path, LoadPurpose::Navigate { select });
    }

    fn go_up(&mut self, side: Side) {
        let (parent, current) = {
            let pane = self.pane(side);
            let Some(parent) = pane.parent.clone() else {
                self.show_toast("これ以上上のフォルダはありません", false);
                return;
            };
            (parent, pane.path.clone())
        };
        if self
            .filename_search
            .as_ref()
            .is_some_and(|search| search.side == side)
        {
            self.filename_search = None;
        }
        let select = if archive::is_virtual(&current) {
            match archive::decode_virtual(&current) {
                Some(location) if location.inner.is_empty() => Some(location.archive),
                _ => Some(current),
            }
        } else {
            Some(current)
        };
        self.request_listing(side, parent, LoadPurpose::Parent { select });
    }

    /// AFX style `Shift+BS`: leave an archive entirely and select the archive
    /// file in its real parent folder.
    fn exit_virtual(&mut self, side: Side) {
        let current = self.pane(side).path.clone();
        let Some(location) = archive::decode_virtual(&current) else {
            return;
        };
        if let Some(parent) = location.archive.parent() {
            self.navigate(side, parent.to_path_buf(), Some(location.archive));
        }
    }

    fn go_back(&mut self, side: Side) {
        let target = self.pane(side).back_stack.last().cloned();
        match target {
            Some(path) => self.request_listing(side, path, LoadPurpose::Back { select: None }),
            None => self.show_toast("これより前の履歴はありません", false),
        }
    }

    fn go_forward(&mut self, side: Side) {
        let target = self.pane(side).forward_stack.last().cloned();
        match target {
            Some(path) => self.request_listing(side, path, LoadPurpose::Forward { select: None }),
            None => self.show_toast("これより先の履歴はありません", false),
        }
    }

    fn switch_pane(&mut self) {
        self.active = self.active.other();
        if self.thumbnail_view && remote::is_remote(&self.active_pane().path) {
            // The single-pane thumbnail grid can only decode local files.
            self.thumbnail_view = false;
            self.invalidate_thumbnails();
            self.show_toast(
                "SSH / SCP モードはサムネイル表示に対応しないため、2ペイン表示に戻しました",
                false,
            );
            self.ctx.request_repaint();
            return;
        }
        if self.thumbnail_view {
            self.invalidate_thumbnails();
            let pane = self.pane_mut(self.active);
            pane.scroll_offset = 0.0;
            pane.scroll_to_cursor = true;
        }
    }

    fn follow_other_pane(&mut self) {
        let target = self.pane(self.active.other()).path.clone();
        self.navigate(self.active, target, None);
    }

    /// `Shift+O`: make the opposite pane follow the current pane's folder.
    fn follow_active_pane(&mut self) {
        let target = self.pane(self.active).path.clone();
        let (side, target) = mirror_pane_target(self.active, &target);
        self.navigate(side, target, None);
    }

    fn open_command_input(&mut self) {
        if remote::is_remote(&self.active_pane().path) {
            self.show_toast("SSH / SCP モードではコマンドを実行できません", false);
            return;
        }
        if archive::is_virtual(&self.active_pane().path) {
            self.show_toast("書庫内ではコマンドを実行できません", true);
            return;
        }
        let Some(entry) = self.active_pane().current_real().cloned() else {
            self.show_toast("コマンド対象の項目がありません", true);
            return;
        };
        let cwd = self.active_pane().path.clone();
        self.open_modal(Modal::CommandInput(Box::new(CommandInputState {
            command: String::new(),
            cwd,
            target: entry.path.clone(),
            target_name: entry.name.clone(),
            target_is_dir: entry.is_dir_like(),
            append_target: true,
            error: None,
            focus: true,
        })));
    }

    fn open_shell_here(&mut self) {
        let cwd = self.active_pane().path.clone();
        if remote::is_remote(&cwd) {
            self.show_toast("SSH / SCP モードではシェルを開けません", false);
            return;
        }
        if archive::is_virtual(&cwd) {
            self.show_toast("書庫内ではシェルを開けません", true);
            return;
        }
        match shell::open_terminal(&cwd) {
            Ok(()) => self.show_toast("現在のフォルダでシェルを開きました", false),
            Err(err) => self.show_toast(err, true),
        }
    }

    fn submit_command(&mut self) {
        let Some(Modal::CommandInput(state)) = self.modal.as_ref() else {
            return;
        };
        let template = state.command.trim().to_owned();
        let target = state.target.clone();
        let cwd = state.cwd.clone();
        let append_target = state.append_target;
        if template.is_empty() {
            if let Some(Modal::CommandInput(state)) = self.modal.as_mut() {
                state.error = Some("コマンドを入力してください".to_owned());
                state.focus = true;
            }
            return;
        }
        if !cwd.is_dir() {
            if let Some(Modal::CommandInput(state)) = self.modal.as_mut() {
                state.error = Some(format!("作業フォルダが見つかりません: {}", cwd.display()));
            }
            return;
        }
        let command = shell::build_shell_command(&template, &target, append_target);
        let job_id = self.next_job_id;
        self.next_job_id += 1;
        let cancel = Arc::new(AtomicBool::new(false));
        self.command_job = Some(CommandJob {
            id: job_id,
            cancel: cancel.clone(),
            cancel_requested: false,
        });
        self.modal = Some(Modal::CommandOutput(Box::new(CommandOutputState {
            command: command.clone(),
            cwd: cwd.clone(),
            output: String::new(),
            status: "実行中…".to_owned(),
            success: false,
            cancelled: false,
            truncated: false,
            running: true,
            scroll_y: 0.0,
            scroll_dirty: false,
            max_scroll_y: 0.0,
        })));
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        thread::spawn(move || {
            let result = shell::execute_command(&cwd, &command, &cancel);
            let _ = tx.send(AppEvent::CommandDone { job_id, result });
            ctx.request_repaint();
        });
        self.ctx.request_repaint();
    }

    fn cancel_command(&mut self) {
        if let Some(job) = self.command_job.as_mut() {
            job.cancel_requested = true;
            job.cancel.store(true, Ordering::Relaxed);
        }
    }

    fn handle_command_done(&mut self, job_id: u64, result: Result<shell::CommandResult, String>) {
        if !self
            .command_job
            .as_ref()
            .is_some_and(|job| job.id == job_id)
        {
            return;
        }
        self.command_job = None;
        if let Some(Modal::CommandOutput(state)) = self.modal.as_mut() {
            state.running = false;
            state.scroll_y = 0.0;
            state.scroll_dirty = false;
            state.max_scroll_y = 0.0;
            match result {
                Ok(result) => {
                    state.output = result.output;
                    state.status = result.status;
                    state.success = result.success;
                    state.cancelled = result.cancelled;
                    state.truncated = result.truncated;
                }
                Err(err) => {
                    state.output.clear();
                    state.status = err;
                    state.success = false;
                    state.cancelled = false;
                    state.truncated = false;
                }
            }
        }
        self.ctx.request_repaint();
    }

    fn handle_command_output_keys(&mut self, ctx: &egui::Context) -> bool {
        let Some(Modal::CommandOutput(state)) = self.modal.as_mut() else {
            return false;
        };
        if state.running {
            return false;
        }
        const LINE_H: f32 = 18.0;
        const PAGE_LINES: f32 = 10.0;
        let mut delta = 0.0;
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowUp)) {
            delta = -LINE_H;
        } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowDown)) {
            delta = LINE_H;
        } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::PageUp)) {
            delta = -LINE_H * PAGE_LINES;
        } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::PageDown)) {
            delta = LINE_H * PAGE_LINES;
        } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Home)) {
            state.scroll_y = 0.0;
            state.scroll_dirty = true;
            return true;
        } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::End)) {
            state.scroll_y = state.max_scroll_y;
            state.scroll_dirty = true;
            return true;
        }
        if delta == 0.0 {
            return false;
        }
        state.scroll_y = (state.scroll_y + delta).clamp(0.0, state.max_scroll_y.max(0.0));
        state.scroll_dirty = true;
        true
    }

    /// Plain left/right arrows move toward the pane on that side. When the
    /// arrow points outward from the active pane, move to the parent folder.
    fn horizontal_arrow(&mut self, direction: Side) {
        match horizontal_arrow_policy(self.active, direction) {
            HorizontalArrow::SwitchTo(side) => self.active = side,
            HorizontalArrow::Parent => self.go_up(self.active),
        }
    }

    fn cycle_windows_drive(&mut self, forward: bool) {
        if !cfg!(windows) {
            return;
        }
        let mut drives: Vec<PathBuf> = fs::list_places()
            .into_iter()
            .filter(|place| place.kind == fs::PlaceKind::Drive)
            .map(|place| place.path)
            .collect();
        drives.sort_by_key(|path| windows_drive_root_letter(path));
        let current = windows_drive_letter(&self.pane(self.active).path);
        if let Some(target) = adjacent_windows_drive(&drives, current, forward) {
            if target != self.pane(self.active).path {
                self.navigate(self.active, target, None);
            }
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
                if self.thumbnail_view && side == self.active {
                    self.invalidate_thumbnails();
                }
                let old_path = self.pane(side).path.clone();
                {
                    let show_hidden = self.show_hidden;
                    let pane = self.pane_mut(side);
                    pane.apply_listing(listing, show_hidden, &purpose);
                }
                {
                    let new_path = self.pane(side).path.clone();
                    let pane = self.pane_mut(side);
                    match &purpose {
                        LoadPurpose::Navigate { .. } | LoadPurpose::Parent { .. } => {
                            pane.back_stack.push(old_path);
                            pane.forward_stack.clear();
                            pane.note_visit(&new_path);
                        }
                        LoadPurpose::Back { .. } => {
                            pane.back_stack.pop();
                            pane.forward_stack.push(old_path);
                            pane.note_visit(&new_path);
                        }
                        LoadPurpose::Forward { .. } => {
                            pane.forward_stack.pop();
                            pane.back_stack.push(old_path);
                            pane.note_visit(&new_path);
                        }
                        LoadPurpose::Initial => pane.note_visit(&new_path),
                        LoadPurpose::Refresh => {}
                    }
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
                if let Some((connect_side, expected_seq, input)) = self.connecting_remote.clone() {
                    if connect_side == side {
                        self.connecting_remote = None;
                        if seq == expected_seq && remote::is_remote(&path) {
                            self.remember_remote_target(&input);
                            self.show_toast(
                                format!(
                                    "SSH / SCP に接続しました: {}",
                                    archive::display_location(&path)
                                ),
                                false,
                            );
                        }
                    }
                }
                self.ctx.request_repaint();
            }
            Err(err) => {
                let connect_error = self.connecting_remote.as_ref().is_some_and(
                    |(connect_side, expected_seq, _)| *connect_side == side && seq == *expected_seq,
                );
                if self
                    .connecting_remote
                    .as_ref()
                    .is_some_and(|(connect_side, _, _)| *connect_side == side)
                {
                    self.connecting_remote = None;
                    if connect_error {
                        self.pane_mut(side).loading = false;
                        self.show_alert("SSH / SCP に接続できません", err);
                        return;
                    }
                }
                let current_path = self.pane(side).path.clone();
                let allow_fallback = !remote::is_remote(&current_path)
                    && matches!(purpose, LoadPurpose::Refresh | LoadPurpose::Initial);
                if allow_fallback {
                    let fallback = if archive::is_virtual(&current_path) {
                        archive::real_anchor(&current_path)
                            .and_then(|parent| nearest_existing_dir(&parent))
                    } else {
                        current_path.parent().and_then(nearest_existing_dir)
                    };
                    if let Some(fallback) = fallback {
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
                    if self.active_job.is_none()
                        && self.archive_job.is_none()
                        && !self.pending_delete
                    {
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
                AppEvent::ArchiveProgress { job_id, progress } => {
                    if self.archive_job.as_ref().is_some_and(|j| j.id == job_id) {
                        self.archive_progress = Some(progress);
                    }
                }
                AppEvent::ArchiveDone { job_id, result } => {
                    self.handle_archive_done(job_id, result)
                }
                AppEvent::CommandDone { job_id, result } => {
                    self.handle_command_done(job_id, result)
                }
                AppEvent::AudioDone { id, result } => self.handle_audio_done(id, result),
                AppEvent::DeleteDone {
                    side,
                    direct,
                    results,
                } => self.handle_delete_done(side, direct, results),
                AppEvent::ViewerReady { request_id, result } => {
                    self.handle_viewer_ready(request_id, result)
                }
                AppEvent::PdfPageReady {
                    request_id,
                    page_index,
                    result,
                } => self.handle_pdf_page_ready(request_id, page_index, result),
                AppEvent::ViewerPdfTextReady {
                    request_id,
                    seq,
                    result,
                } => self.handle_viewer_pdf_text_ready(request_id, seq, result),
                AppEvent::RemoteArchiveReady { request_id, result } => {
                    self.handle_remote_archive_ready(request_id, result)
                }
                AppEvent::RemoteAudioReady { request_id, result } => {
                    self.handle_remote_audio_ready(request_id, result)
                }
                AppEvent::ViewerBinaryChunk {
                    request_id,
                    offset,
                    result,
                } => self.handle_viewer_binary_chunk(request_id, offset, result),
                AppEvent::ViewerBinarySearch {
                    request_id,
                    seq,
                    result,
                } => self.handle_viewer_binary_search(request_id, seq, result),
                AppEvent::ThumbnailReady {
                    generation,
                    path,
                    result,
                } => self.handle_thumbnail_ready(generation, path, result),
                AppEvent::NetworkDone { request_id, result } => {
                    if request_id == self.network_seq {
                        self.handle_network_done(result);
                    }
                }
                #[cfg(target_os = "macos")]
                AppEvent::Menu(id) => self.handle_menu(&id),
            }
        }
    }

    fn invalidate_thumbnails(&mut self) {
        self.thumbnail_generation = self.thumbnail_generation.wrapping_add(1);
        self.thumbnail_cache.clear();
        self.thumbnail_pending.clear();
    }

    fn toggle_thumbnail_view(&mut self) {
        if !self.thumbnail_view && remote::is_remote(&self.active_pane().path) {
            self.show_toast("SSH / SCP モードではサムネイル表示を使えません", false);
            return;
        }
        self.thumbnail_view = !self.thumbnail_view;
        self.invalidate_thumbnails();
        for side in [Side::Left, Side::Right] {
            let pane = self.pane_mut(side);
            pane.scroll_offset = 0.0;
            pane.scroll_to_cursor = true;
        }
        self.ctx.request_repaint();
    }

    fn handle_thumbnail_ready(
        &mut self,
        generation: u64,
        path: PathBuf,
        result: Result<fs::ImageThumbnail, String>,
    ) {
        if generation != self.thumbnail_generation {
            return;
        }
        self.thumbnail_pending.remove(&path);
        self.thumbnail_clock = self.thumbnail_clock.wrapping_add(1);
        let clock = self.thumbnail_clock;
        let state = match result {
            Ok(thumbnail) => {
                let image = egui::ColorImage::from_rgba_unmultiplied(
                    [thumbnail.width as usize, thumbnail.height as usize],
                    &thumbnail.pixels,
                );
                let texture = self.ctx.load_texture(
                    format!("spearmint-thumb-{generation}-{clock}"),
                    image,
                    egui::TextureOptions::LINEAR,
                );
                ThumbnailState::Ready {
                    texture,
                    width: thumbnail.width,
                    height: thumbnail.height,
                }
            }
            Err(_) => ThumbnailState::Failed,
        };
        self.thumbnail_cache.insert(
            path,
            ThumbnailCacheEntry {
                state,
                last_used: clock,
            },
        );
        while self.thumbnail_cache.len() > THUMB_CACHE_LIMIT {
            let Some(oldest) = self
                .thumbnail_cache
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(path, _)| path.clone())
            else {
                break;
            };
            self.thumbnail_cache.remove(&oldest);
        }
        self.ctx.request_repaint();
    }

    fn ensure_thumbnail(&mut self, path: PathBuf) {
        self.thumbnail_clock = self.thumbnail_clock.wrapping_add(1);
        let clock = self.thumbnail_clock;
        if let Some(entry) = self.thumbnail_cache.get_mut(&path) {
            entry.last_used = clock;
            return;
        }
        if self.thumbnail_pending.contains(&path)
            || self.thumbnail_pending.len() >= THUMB_MAX_IN_FLIGHT
        {
            return;
        }
        self.thumbnail_pending.insert(path.clone());
        let generation = self.thumbnail_generation;
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        thread::spawn(move || {
            let result = fs::decode_image_thumbnail(&path, fs::THUMBNAIL_MAX_SIDE);
            let _ = tx.send(AppEvent::ThumbnailReady {
                generation,
                path,
                result,
            });
            ctx.request_repaint();
        });
    }

    fn process_due_refreshes(&mut self, ctx: &egui::Context) {
        if self.active_job.is_some() || self.archive_job.is_some() || self.pending_delete {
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
        if archive::is_virtual(path) || remote::is_remote(path) {
            self.watchers[idx] = None;
            self.watched_paths[idx] = None;
            return;
        }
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
        // The current remote location is intentionally session-only: keep the
        // last local folder in config so the next launch never dials a host.
        // Its history entries may be saved, but only open when chosen.
        let left = if remote::is_remote(&self.left.path)
            || archive::is_remote_backed(&self.left.path)
            || fs::is_webdav_mount_path(&self.left.path)
        {
            None
        } else {
            Some(
                archive::real_anchor(&self.left.path)
                    .unwrap_or_else(|| self.left.path.clone())
                    .to_string_lossy()
                    .into_owned(),
            )
        };
        let right = if remote::is_remote(&self.right.path)
            || archive::is_remote_backed(&self.right.path)
            || fs::is_webdav_mount_path(&self.right.path)
        {
            None
        } else {
            Some(
                archive::real_anchor(&self.right.path)
                    .unwrap_or_else(|| self.right.path.clone())
                    .to_string_lossy()
                    .into_owned(),
            )
        };
        let history_left = paths_to_config(&self.left.history);
        let history_right = paths_to_config(&self.right.history);
        let back_left = paths_to_config(&self.left.back_stack);
        let back_right = paths_to_config(&self.right.back_stack);
        let forward_left = paths_to_config(&self.left.forward_stack);
        let forward_right = paths_to_config(&self.right.forward_stack);
        let mut changed = false;
        let set_path = |slot: &mut Option<String>, value: String| {
            if slot.as_deref() != Some(value.as_str()) {
                *slot = Some(value);
                true
            } else {
                false
            }
        };
        if let Some(left) = left {
            changed |= set_path(&mut self.config.left_path, left);
        }
        if let Some(right) = right {
            changed |= set_path(&mut self.config.right_path, right);
        }
        let set_paths = |slot: &mut Vec<String>, value: Vec<String>| {
            if slot != &value {
                *slot = value;
                true
            } else {
                false
            }
        };
        changed |= set_paths(&mut self.config.history_left, history_left);
        changed |= set_paths(&mut self.config.history_right, history_right);
        changed |= set_paths(&mut self.config.back_left, back_left);
        changed |= set_paths(&mut self.config.back_right, back_right);
        changed |= set_paths(&mut self.config.forward_left, forward_left);
        changed |= set_paths(&mut self.config.forward_right, forward_right);
        self.config.show_hidden = self.show_hidden;
        self.config.scanlines = self.scanlines;
        self.config.show_key_hints = self.show_key_hints;
        self.config.filer_font_size = self.filer_font_size;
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
        self.config.show_key_hints = self.show_key_hints;
        self.config.theme = self.theme;
        self.config.sort_left = self.left.sort;
        self.config.sort_right = self.right.sort;
        self.config.file_mask_left = self.left.mask.raw.clone();
        self.config.file_mask_right = self.right.mask.raw.clone();
        self.config.audio_loop_one = self.audio_loop_one;
        self.config.history_left = paths_to_config(&self.left.history);
        self.config.history_right = paths_to_config(&self.right.history);
        self.config.back_left = paths_to_config(&self.left.back_stack);
        self.config.back_right = paths_to_config(&self.right.back_stack);
        self.config.forward_left = paths_to_config(&self.left.forward_stack);
        self.config.forward_right = paths_to_config(&self.right.forward_stack);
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

    fn toggle_key_hints(&mut self) {
        self.show_key_hints = !self.show_key_hints;
        self.save_settings();
        self.ctx.request_repaint();
    }

    fn set_filer_font_size(&mut self, size: FilerFontSize) {
        if self.filer_font_size == size {
            return;
        }
        self.filer_font_size = size;
        for side in [Side::Left, Side::Right] {
            self.pane_mut(side).scroll_to_cursor = true;
        }
        self.save_settings();
        self.ctx.request_repaint();
    }

    fn commit_external_editor(&mut self, raw: &str) -> Result<(), String> {
        let normalized = fs::resolve_editor_setting(raw)?;
        let mut next = self.config.clone();
        next.external_editor = normalized.clone();
        config::save_config(&next)?;
        self.config = next;
        self.settings_editor_input = normalized;
        self.settings_editor_error = None;
        Ok(())
    }

    fn apply_external_editor_path(&mut self) {
        let value = self.settings_editor_input.clone();
        if let Err(err) = self.commit_external_editor(&value) {
            self.settings_editor_error = Some(err);
        }
    }

    fn use_builtin_editor(&mut self) {
        if let Err(err) = self.commit_external_editor("") {
            self.settings_editor_error = Some(err);
        }
    }

    fn use_external_editor_preset(&mut self, preset: EditorPreset) {
        let Some(path) = fs::find_editor_preset(preset) else {
            let name = match preset {
                EditorPreset::VsCode => "VS Code",
                EditorPreset::Zed => "Zed",
            };
            self.settings_editor_error = Some(format!(
                "{name} が見つかりません。下の欄にフルパスを入力して「適用」してください。"
            ));
            return;
        };
        let value = path.to_string_lossy().into_owned();
        if let Err(err) = self.commit_external_editor(&value) {
            self.settings_editor_error = Some(err);
        }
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
                format!("Spearmint {}", env!("CARGO_PKG_VERSION")),
                "X68000 スタイルの 2 画面ファイルマネージャー\nRust + egui / MIT License\n\nフォント: DotGothic16 / Silkscreen (SIL OFL 1.1)",
            ),
            "settings" => self.open_settings(),
            "quit" | "close_window" => {
                self.ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            "new_folder" => self.open_new_folder(),
            "jump" => self.open_jump(self.active),
            "history" => self.open_history(),
            "favorites" => self.open_favorites(),
            "places" => self.open_places(),
            "network" => self.open_network(),
            "refresh" => {
                self.refresh_both();
                self.show_toast("再読み込みしました", false);
            }
            "rename" => self.start_rename(),
            "delete" => self.open_delete(false),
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
        self.filename_search = None;
        self.modal = Some(modal);
    }

    fn request_close_modal(&mut self, _ctx: &egui::Context) {
        if matches!(self.modal, Some(Modal::CommandOutput(_))) && self.command_job.is_some() {
            self.cancel_command();
            return;
        }
        let Some(modal) = self.modal.as_mut() else {
            return;
        };
        match modal {
            Modal::Progress { .. } | Modal::ArchiveProgress { .. } => {}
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
        if remote::is_remote(&self.active_pane().path) {
            self.show_toast("SSH / SCP モードでは名前を変更できません", false);
            return;
        }
        if archive::is_virtual(&self.active_pane().path) {
            self.show_toast("書庫内は読み取り専用です", false);
            return;
        }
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
        self.open_modal(Modal::Help {
            scroll_y: 0.0,
            scroll_dirty: true,
            scroll_to_bottom: false,
        });
    }

    fn open_settings(&mut self) {
        self.settings_editor_input = self.config.external_editor.clone();
        self.settings_editor_error = None;
        self.open_modal(Modal::Settings);
    }

    fn open_places(&mut self) {
        self.open_menu(MenuKind::Places);
    }

    fn open_network(&mut self) {
        self.open_menu(MenuKind::Network);
    }

    fn open_network_connect(&mut self) {
        self.open_modal(Modal::NetworkConnect {
            input: String::new(),
            error: None,
            focus: true,
        });
    }

    fn open_remote_connect(&mut self) {
        self.open_modal(Modal::RemoteConnect {
            input: String::new(),
            error: None,
            focus: true,
        });
    }

    fn open_sort(&mut self) {
        let sort = self.active_pane().sort;
        self.open_modal(Modal::Sort(SortModal {
            side: self.active,
            key: sort.key,
            descending: sort.descending,
        }));
    }

    fn open_favorites(&mut self) {
        self.open_menu(MenuKind::Favorites);
    }

    fn open_history(&mut self) {
        self.open_menu(MenuKind::History);
    }

    fn open_menu(&mut self, kind: MenuKind) {
        let modal = self.build_menu(kind);
        if kind == MenuKind::History && modal.entries.is_empty() {
            self.show_toast("履歴はまだありません", false);
            return;
        }
        self.open_modal(Modal::Menu(modal));
    }

    fn history_entries_for(&self, side: Side) -> Vec<MenuEntry> {
        history_menu_entries(self.pane(side))
    }

    fn build_menu(&self, kind: MenuKind) -> MenuModal {
        let side = if kind == MenuKind::History && !self.pane(self.active).has_history() {
            self.active.other()
        } else {
            self.active
        };
        let pane = self.pane(side);
        let mut modal = MenuModal::new(kind, Vec::new(), side);
        match kind {
            MenuKind::Places => {
                modal.entries = fs::list_places()
                    .into_iter()
                    .map(|place| MenuEntry {
                        label: place.label,
                        hint: archive::display_location(&place.path),
                        target: MenuTarget::Location(place.path),
                    })
                    .collect();
            }
            MenuKind::Favorites => {
                modal.entries = self
                    .config
                    .jump_dirs
                    .iter()
                    .map(|entry| MenuEntry {
                        label: entry.label.clone(),
                        hint: entry.path.clone(),
                        target: MenuTarget::Location(PathBuf::from(&entry.path)),
                    })
                    .collect();
                let real_current = !archive::is_virtual(&pane.path)
                    && !remote::is_remote(&pane.path)
                    && pane.path.is_dir();
                modal.current = real_current.then(|| pane.path.clone());
                modal.current_registered = modal.current.as_ref().is_some_and(|current| {
                    self.config
                        .jump_dirs
                        .iter()
                        .any(|entry| Path::new(&entry.path) == current.as_path())
                });
            }
            MenuKind::History => {
                modal.history_all = self.history_entries_for(side);
                modal.entries = modal.history_all.clone();
            }
            MenuKind::Network => {
                let mut entries = saved_network_menu_entries(
                    &self.config.saved_remote_targets,
                    &self.config.saved_network_targets,
                );
                entries.extend(fs::list_network_locations().into_iter().map(|location| {
                    MenuEntry {
                        label: location.label,
                        hint: location.detail,
                        target: MenuTarget::Location(location.path),
                    }
                }));
                entries.push(MenuEntry {
                    label: "接続先を入力…".to_owned(),
                    hint: network_connect_hint().to_owned(),
                    target: MenuTarget::ConnectNetwork,
                });
                entries.push(MenuEntry {
                    label: "SSH / SCP 接続…".to_owned(),
                    hint: "user@host:/path ・ 鍵 / ssh-agent / ~/.ssh/config を使用".to_owned(),
                    target: MenuTarget::ConnectRemote,
                });
                modal.entries = entries;
            }
        }
        modal
    }

    fn toggle_current_favorite(&mut self) {
        let current = self.pane(self.active).path.clone();
        if remote::is_remote(&current) {
            self.show_toast("SSH / SCP のフォルダは登録できません", false);
            return;
        }
        if archive::is_virtual(&current) {
            self.show_toast("書庫内のフォルダは登録できません", false);
            return;
        }
        if !current.is_dir() {
            return;
        }
        let path_text = current.to_string_lossy().into_owned();
        let existing = self
            .config
            .jump_dirs
            .iter()
            .position(|entry| Path::new(&entry.path) == current.as_path());
        let message = if let Some(index) = existing {
            self.config.jump_dirs.remove(index);
            "登録を解除しました"
        } else {
            let label = archive::location_name(&current);
            self.config.jump_dirs.insert(
                0,
                JumpEntry {
                    label,
                    path: path_text,
                },
            );
            "現在のフォルダを登録しました"
        };
        let _ = config::save_config(&self.config);
        let mut rebuilt = self.build_menu(MenuKind::Favorites);
        rebuilt.selected = if rebuilt.entries.is_empty() {
            0
        } else {
            rebuilt.selected.min(rebuilt.entries.len() - 1)
        };
        if let Some(Modal::Menu(menu)) = self.modal.as_mut() {
            *menu = rebuilt;
        }
        self.show_toast(message, false);
    }

    fn move_favorite(&mut self, index: usize, delta: isize) {
        let Some(target) = swap_favorite_entry(&mut self.config.jump_dirs, index, delta) else {
            return;
        };
        let _ = config::save_config(&self.config);
        if let Some(Modal::Menu(menu)) = self.modal.as_mut() {
            if menu.kind == MenuKind::Favorites
                && index < menu.entries.len()
                && target < menu.entries.len()
            {
                menu.entries.swap(index, target);
                menu.selected = target;
                menu.scroll_selected = true;
            }
        }
        self.ctx.request_repaint();
    }

    fn open_jump(&mut self, side: Side) {
        let base = archive::real_anchor(&self.pane(side).path).unwrap_or_else(|| self.home.clone());
        let path = base.to_string_lossy().into_owned();
        self.open_modal(Modal::Jump {
            input: path,
            error: None,
            focus: true,
        });
    }

    fn open_new_folder(&mut self) {
        if remote::is_remote(&self.active_pane().path) {
            self.show_toast("SSH / SCP モードではフォルダを作成できません", false);
            return;
        }
        if archive::is_virtual(&self.active_pane().path) {
            self.show_toast("書庫内は読み取り専用です", false);
            return;
        }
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

    fn open_file_mask(&mut self) {
        let side = self.active;
        let input = self.pane(side).mask.raw.clone();
        self.open_modal(Modal::FileMask {
            side,
            input,
            error: None,
            focus: true,
        });
    }

    fn open_filename_search(&mut self) {
        if self.filename_search.is_some() {
            return;
        }
        let side = self.active;
        let pane = self.pane(side);
        let previous_filter = pane.name_filter.clone();
        let previous_cursor = pane.current().map(|entry| entry.path.clone());
        self.filename_search = Some(FilenameSearch {
            side,
            query: String::new(),
            previous_filter,
            previous_cursor,
        });
        if !self.pane(side).name_filter.is_empty() {
            self.pane_mut(side).name_filter.clear();
            self.apply_pane_name_filter(side);
        }
        self.ctx.request_repaint();
    }

    fn toggle_filer_fullscreen(&mut self, ctx: &egui::Context) {
        let fullscreen = !self.filer_fullscreen;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(fullscreen));
        self.filer_fullscreen = fullscreen;
        if fullscreen {
            self.viewer_fullscreen = false;
        }
        ctx.request_repaint();
    }

    fn apply_pane_name_filter(&mut self, side: Side) {
        let show_hidden = self.show_hidden;
        self.pane_mut(side).apply_name_filter(show_hidden);
        self.ctx.request_repaint();
    }

    fn sync_filename_search_filter(&mut self) {
        let Some((side, query)) = self
            .filename_search
            .as_ref()
            .map(|search| (search.side, search.query.clone()))
        else {
            return;
        };
        self.pane_mut(side).name_filter = query;
        self.apply_pane_name_filter(side);
    }

    fn accept_filename_search(&mut self) {
        if self.filename_search.take().is_some() {
            self.ctx.request_repaint();
        }
    }

    fn cancel_filename_search(&mut self) {
        let Some(search) = self.filename_search.take() else {
            return;
        };
        let side = search.side;
        let show_hidden = self.show_hidden;
        {
            let pane = self.pane_mut(side);
            pane.name_filter = search.previous_filter;
            pane.apply_name_filter(show_hidden);
            if let Some(path) = search.previous_cursor.as_deref() {
                pane.select_path(path);
            }
        }
        self.ctx.request_repaint();
    }

    fn clear_active_name_filter(&mut self) {
        let side = self.active;
        if self.pane(side).name_filter.is_empty() {
            return;
        }
        self.pane_mut(side).name_filter.clear();
        self.apply_pane_name_filter(side);
    }

    fn handle_filename_search_keys(&mut self, ctx: &egui::Context) {
        let Some(side) = self.filename_search.as_ref().map(|search| search.side) else {
            return;
        };
        if ctx.input_mut(|i| {
            i.consume_key(Modifiers::COMMAND, Key::Q) || i.consume_key(Modifiers::COMMAND, Key::W)
        }) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            self.cancel_filename_search();
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) {
            self.accept_filename_search();
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowUp)) {
            self.pane_mut(side).move_cursor(-1);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowDown)) {
            self.pane_mut(side).move_cursor(1);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::PageUp)) {
            self.pane_mut(side).move_page(-1.0);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::PageDown)) {
            self.pane_mut(side).move_page(1.0);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Home)) {
            self.pane_mut(side).set_cursor(0);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::End)) {
            let pane = self.pane_mut(side);
            if !pane.rows.is_empty() {
                let last = pane.rows.len() - 1;
                pane.set_cursor(last);
            }
            return;
        }
        let space_key = ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Space));
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Backspace)) {
            let mut changed = false;
            if let Some(search) = self.filename_search.as_mut() {
                changed = search.query.pop().is_some();
            }
            if changed {
                self.sync_filename_search_filter();
            }
            return;
        }
        let mut text: String = ctx.input(|i| {
            i.events
                .iter()
                .filter_map(|event| match event {
                    egui::Event::Text(text) => Some(text.as_str()),
                    egui::Event::Paste(text) => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("")
        });
        if space_key && !text.contains(' ') {
            text.push(' ');
        }
        if text.is_empty() {
            return;
        }
        let mut changed = false;
        if let Some(search) = self.filename_search.as_mut() {
            let mut char_count = search.query.chars().count();
            for ch in text.chars() {
                if ch.is_control() {
                    continue;
                }
                if char_count >= 128 {
                    break;
                }
                search.query.push(ch);
                char_count += 1;
                changed = true;
            }
        }
        if changed {
            self.sync_filename_search_filter();
        }
    }

    fn open_quit(&mut self) {
        self.open_modal(Modal::ConfirmQuit);
    }

    fn open_delete(&mut self, direct: bool) {
        if remote::is_remote(&self.active_pane().path) {
            self.show_toast("SSH / SCP モードでは削除できません", false);
            return;
        }
        if archive::is_virtual(&self.active_pane().path) {
            self.show_toast("書庫内は読み取り専用です", false);
            return;
        }
        let targets = self.active_pane().targets();
        if targets.is_empty() {
            self.show_toast(
                if direct {
                    "削除する項目がありません"
                } else {
                    "ゴミ箱へ移動する項目がありません"
                },
                false,
            );
            return;
        }
        self.open_modal(Modal::ConfirmDelete {
            paths: targets,
            direct,
        });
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
        if remote::is_remote(&entry.path) {
            if has_audio_plugin(&self.plugins, &entry.path, &entry.name) {
                self.start_audio_file(entry.path, entry.name);
            } else {
                self.open_remote_viewer(entry.path, entry.name);
            }
            return;
        }
        if !archive::is_virtual(&entry.path) {
            if let Some(plugin) = self.plugins.find_for_path(&entry.path).cloned() {
                self.run_plugin(plugin, entry.path, entry.name);
                return;
            }
        }
        self.open_viewer(entry.path, entry.name);
    }

    fn run_plugin(&mut self, plugin: Plugin, path: PathBuf, name: String) {
        match plugin.action.clone() {
            PluginAction::Audio => self.start_audio_file(path, name),
            PluginAction::Command(_) => match plugin::launch_plugin(&plugin, &path) {
                Ok(()) => self.show_toast(
                    format!("プラグイン「{}」を起動しました: {name}", plugin.name),
                    false,
                ),
                Err(err) => self.show_toast(err, true),
            },
        }
    }

    fn start_audio_file(&mut self, path: PathBuf, name: String) {
        let (queue, queue_index) = self.audio_queue_for_path(&path);
        if remote::is_remote(&path) {
            self.start_remote_audio(path, name, queue, queue_index, true);
        } else {
            self.remote_audio_pending = None;
            self.start_audio_at(path, name, queue, queue_index, true);
        }
    }

    fn start_remote_audio(
        &mut self,
        remote_path: PathBuf,
        name: String,
        queue: Vec<PathBuf>,
        queue_index: usize,
        announce: bool,
    ) {
        let cache_path = match self.remote_cache_target(&name) {
            Ok(path) => path,
            Err(err) => {
                self.show_alert("リモート音声をダウンロードできません", err);
                return;
            }
        };
        self.remote_audio_seq = self.remote_audio_seq.wrapping_add(1).max(1);
        let request_id = self.remote_audio_seq;
        self.remote_audio_pending = Some(RemoteAudioPending {
            request_id,
            cache_path: cache_path.clone(),
            name: name.clone(),
            queue,
            queue_index,
            announce,
        });
        if announce {
            self.show_toast(format!("リモート音声を取得しています… {name}"), false);
        }
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        thread::spawn(move || {
            let result = remote::download_file_to(&remote_path, &cache_path);
            let _ = tx.send(AppEvent::RemoteAudioReady { request_id, result });
            ctx.request_repaint();
        });
    }

    fn handle_remote_audio_ready(&mut self, request_id: u64, result: Result<(), String>) {
        let Some(pending) = self.remote_audio_pending.as_ref() else {
            return;
        };
        if pending.request_id != request_id {
            return;
        }
        let pending = self.remote_audio_pending.take().expect("checked above");
        if let Err(err) = result {
            self.show_alert("リモート音声を再生できません", err);
            return;
        }
        self.start_audio_at(
            pending.cache_path,
            pending.name,
            pending.queue,
            pending.queue_index,
            pending.announce,
        );
    }

    fn audio_queue_for_path(&self, path: &Path) -> (Vec<PathBuf>, usize) {
        build_audio_queue(&self.plugins, &self.active_pane().rows, path)
    }

    fn spawn_audio_backend(
        &mut self,
        path: &Path,
        duration: Option<Duration>,
        fade_in: bool,
        fade_out: bool,
        start_at: Duration,
    ) -> Result<AudioBackendStart, String> {
        match plugin::start_audio_from(path, duration, fade_in, fade_out, start_at) {
            Ok(plugin::AudioStart::Managed(audio)) => {
                let plugin::ManagedAudio {
                    player,
                    child,
                    fade_out,
                } = audio;
                let id = self.next_job_id;
                self.next_job_id += 1;
                let cancel = Arc::new(AtomicBool::new(false));
                let worker_cancel = cancel.clone();
                let tx = self.tx.clone();
                let ctx = self.ctx.clone();
                let handle = thread::spawn(move || {
                    let result = plugin::wait_audio(child, &worker_cancel);
                    let _ = tx.send(AppEvent::AudioDone { id, result });
                    ctx.request_repaint();
                });
                Ok(AudioBackendStart::Managed(AudioProcess {
                    id,
                    player,
                    cancel,
                    fade_out,
                    handle,
                }))
            }
            Ok(plugin::AudioStart::Detached { player }) => {
                Ok(AudioBackendStart::Detached { player })
            }
            Err(err) => Err(err),
        }
    }

    fn start_audio_at(
        &mut self,
        path: PathBuf,
        initial_title: String,
        queue: Vec<PathBuf>,
        queue_index: usize,
        announce: bool,
    ) {
        let metadata = plugin::read_audio_metadata(&path);
        // Tracker files prefer the title reported by openmpt123 --info;
        // the file name is only a fallback when no metadata title exists.
        let title = metadata
            .as_ref()
            .and_then(|metadata| metadata.title.clone())
            .unwrap_or_else(|| initial_title.clone());
        let artist = metadata
            .as_ref()
            .and_then(|metadata| metadata.artist.clone())
            .unwrap_or_default();
        let duration = metadata.as_ref().and_then(|metadata| metadata.duration);
        let display_title = audio_display_title(&title, &artist);
        let fade_in = self.audio_playback.is_some() || !announce;
        let fade_out = self.audio_loop_one
            || queue
                .iter()
                .skip(queue_index.saturating_add(1))
                .any(|candidate| audio_queue_entry_exists(candidate));
        match self.spawn_audio_backend(&path, duration, fade_in, fade_out, Duration::ZERO) {
            Ok(AudioBackendStart::Managed(process)) => {
                let _ = self.stop_audio_playback();
                let player = process.player.clone();
                self.audio_playback = Some(AudioPlayback {
                    id: process.id,
                    title,
                    artist,
                    duration,
                    path,
                    queue,
                    queue_index,
                    player: player.clone(),
                    started: Instant::now(),
                    position_base: Duration::ZERO,
                    paused_at: None,
                    cancel: process.cancel,
                    fade_out: process.fade_out,
                    handle: Some(process.handle),
                });
                if announce {
                    self.show_toast(
                        format!(
                            "再生中: {display_title}（{player}） ・ 停止は Shift+P / 一時停止は Shift+P → Space"
                        ),
                        false,
                    );
                }
            }
            Ok(AudioBackendStart::Detached { player }) => {
                let _ = self.stop_audio_playback();
                if announce {
                    self.show_toast(
                        format!("{player} で再生を開始しました: {display_title}"),
                        false,
                    );
                }
            }
            Err(err) => self.show_toast(err, true),
        }
    }

    fn toggle_audio_pause(&mut self) {
        let Some((paused, can_pause)) = self.audio_playback.as_ref().map(|playback| {
            (
                playback.is_paused(),
                plugin::audio_player_supports_pause(&playback.player),
            )
        }) else {
            return;
        };
        if !can_pause {
            self.show_toast("この音声プレーヤーは一時停止・再開に対応していません", true);
            return;
        }
        if paused {
            self.resume_audio_playback();
            return;
        }
        let new_id = self.next_job_id;
        self.next_job_id += 1;
        let Some(playback) = self.audio_playback.as_mut() else {
            return;
        };
        let raw_position = playback.position();
        let position = playback
            .duration
            .map_or(raw_position, |duration| raw_position.min(duration));
        playback.paused_at = Some(position);
        playback.position_base = position;
        playback.cancel.store(true, Ordering::Relaxed);
        if let Some(handle) = playback.handle.take() {
            let _ = handle.join();
        }
        playback.fade_out = None;
        // The cancelled worker may still deliver AudioDone for the old id.
        // A fresh id keeps that stale completion from touching paused state.
        playback.id = new_id;
        self.ctx.request_repaint();
    }

    fn resume_audio_playback(&mut self) {
        let (path, duration, position, fade_out) = {
            let Some(playback) = self.audio_playback.as_ref() else {
                return;
            };
            let Some(position) = playback.paused_at else {
                return;
            };
            let fade_out = self.audio_loop_one
                || playback
                    .queue
                    .iter()
                    .skip(playback.queue_index.saturating_add(1))
                    .any(|candidate| audio_queue_entry_exists(candidate));
            (playback.path.clone(), playback.duration, position, fade_out)
        };
        match self.spawn_audio_backend(&path, duration, true, fade_out, position) {
            Ok(AudioBackendStart::Managed(process)) => {
                if let Some(playback) = self.audio_playback.as_mut() {
                    playback.id = process.id;
                    playback.player = process.player;
                    playback.cancel = process.cancel;
                    playback.fade_out = process.fade_out;
                    playback.handle = Some(process.handle);
                    playback.position_base = position;
                    playback.started = Instant::now();
                    playback.paused_at = None;
                }
                self.ctx.request_repaint();
            }
            Ok(AudioBackendStart::Detached { .. }) => {
                self.show_toast("このプレーヤーは一時停止から再開できません", true);
            }
            Err(err) => self.show_toast(format!("再開できません: {err}"), true),
        }
    }

    fn stop_audio_playback(&mut self) -> bool {
        let Some(mut playback) = self.audio_playback.take() else {
            return false;
        };
        playback.cancel.store(true, Ordering::Relaxed);
        if let Some(handle) = playback.handle.take() {
            let _ = handle.join();
        }
        true
    }

    fn fade_audio_before_exit(&mut self) {
        let Some(mut playback) = self.audio_playback.take() else {
            return;
        };
        let Some(handle) = playback.handle.take() else {
            return;
        };
        if let Some(fade_out) = &playback.fade_out {
            fade_out.store(true, Ordering::Relaxed);
            let deadline = Instant::now() + Duration::from_millis(2500);
            while !handle.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
        }
        if !handle.is_finished() {
            playback.cancel.store(true, Ordering::Relaxed);
        }
        let _ = handle.join();
    }

    fn handle_audio_done(&mut self, id: u64, result: Result<bool, String>) {
        if !self
            .audio_playback
            .as_ref()
            .is_some_and(|playback| playback.id == id)
        {
            return;
        }
        let mut playback = self.audio_playback.take().expect("checked above");
        playback.cancel.store(true, Ordering::Relaxed);
        if let Some(handle) = playback.handle.take() {
            let _ = handle.join();
        }
        match result {
            Ok(false) => {
                if self.audio_loop_one {
                    let title = playback.title;
                    let artist = playback.artist;
                    let duration = playback.duration;
                    self.start_audio_at(
                        playback.path,
                        title.clone(),
                        playback.queue,
                        playback.queue_index,
                        false,
                    );
                    if let Some(restarted) = self.audio_playback.as_mut() {
                        if restarted.artist.is_empty() {
                            restarted.artist = artist;
                        }
                        if restarted.duration.is_none() {
                            restarted.duration = duration;
                        }
                        if restarted.title.is_empty() {
                            restarted.title = title;
                        }
                    }
                    self.ctx.request_repaint();
                    return;
                }
                let mut next = playback.queue_index.saturating_add(1);
                while next < playback.queue.len() {
                    let path = playback.queue[next].clone();
                    if remote::is_remote(&path) {
                        let fallback = audio_source_name(&path);
                        self.start_remote_audio(path, fallback, playback.queue, next, false);
                        self.ctx.request_repaint();
                        return;
                    }
                    if path.is_file() {
                        let fallback = audio_source_name(&path);
                        self.start_audio_at(path, fallback, playback.queue, next, false);
                        self.ctx.request_repaint();
                        return;
                    }
                    next += 1;
                }
            }
            Ok(true) => {}
            Err(err) => self.show_toast(err, true),
        }
        self.ctx.request_repaint();
    }

    fn goto_playing_track(&mut self) {
        let Some(path) = self
            .audio_playback
            .as_ref()
            .map(|playback| playback.source_path().to_path_buf())
        else {
            return;
        };
        let is_remote = remote::is_remote(&path);
        let parent = if is_remote {
            remote::parent(&path)
        } else {
            path.parent().map(Path::to_path_buf)
        };
        let Some(parent) = parent else {
            return;
        };
        if !is_remote && !parent.is_dir() {
            self.show_toast("再生中の曲のフォルダが見つかりません", true);
            return;
        }
        let side = self.active;
        let name = audio_source_name(&path);
        let mask_hides = {
            let pane = self.pane(side);
            !pane.mask.is_all() && !name.is_empty() && !pane.mask.matches(&name)
        };
        if mask_hides {
            self.pane_mut(side).mask = FileMask::default();
            self.save_settings();
            self.show_toast(
                "再生中の曲を表示するためファイルマスクを解除しました",
                false,
            );
        }
        self.modal = None;
        self.navigate(side, parent, Some(path));
    }

    fn toggle_audio_loop(&mut self) {
        self.audio_loop_one = !self.audio_loop_one;
        self.save_settings();
        self.show_toast(
            if self.audio_loop_one {
                "1曲ループ: ON"
            } else {
                "1曲ループ: OFF"
            },
            false,
        );
    }

    fn open_plugins(&mut self) {
        self.plugins.reload();
        self.open_modal(Modal::Plugins);
    }

    fn reload_plugins(&mut self) {
        self.plugins.reload();
        if self.plugins.errors.is_empty() {
            let external = self
                .plugins
                .plugins
                .iter()
                .filter(|plugin| !plugin.builtin)
                .count();
            self.show_toast(
                format!("プラグインを再読み込みしました（外部 {external} 件）"),
                false,
            );
        } else {
            self.show_toast(
                format!(
                    "プラグイン定義に {} 件のエラーがあります",
                    self.plugins.errors.len()
                ),
                true,
            );
        }
    }

    fn open_plugins_folder(&mut self) {
        let Some(dir) = self.plugins.dir.clone() else {
            self.show_toast("プラグインフォルダを特定できません", true);
            return;
        };
        if let Err(err) = std::fs::create_dir_all(&dir) {
            self.show_toast(format!("プラグインフォルダを作成できません: {err}"), true);
            return;
        }
        if let Err(err) = fs::open_path(&dir) {
            self.show_toast(err, true);
        }
    }

    fn open_viewer(&mut self, path: PathBuf, name: String) {
        self.open_viewer_from(path, name, None);
    }

    fn open_viewer_from(&mut self, path: PathBuf, name: String, source_path: Option<PathBuf>) {
        self.stop_viewer_video();
        if self.filer_fullscreen {
            // The native window is already fullscreen: open the viewer in its
            // fullscreen content-only layout. Closing it returns to the filer
            // in normal windowed mode via the usual viewer-fullscreen exit.
            self.filer_fullscreen = false;
            self.viewer_fullscreen = true;
        }
        self.viewer_seq = self.viewer_seq.wrapping_add(1).max(1);
        let request_id = self.viewer_seq;
        let viewer = ViewerState {
            path: path.clone(),
            source_path: source_path.clone(),
            name,
            request_id,
            content: ViewerContent::Loading,
            search: Box::new(ViewerSearch::default()),
            text_galley: None,
            wrap_text: false,
            text_job_width: None,
            text_line_starts: Vec::new(),
            markdown_preview: false,
            markdown_cache: Rc::new(RefCell::new(egui_commonmark::CommonMarkCache::default())),
            exif_open: false,
            scroll_x: 0.0,
            scroll_y: 0.0,
            max_scroll_x: 0.0,
            max_scroll_y: 0.0,
            scroll_dirty: false,
            scroll_to_bottom: false,
            fit: true,
            zoom: 1.0,
            fit_scale: 0.0,
            image_rotation: 0,
            view_width: 0.0,
            view_height: 0.0,
        };
        self.open_modal(Modal::Viewer(viewer));
        if let Some(remote_path) = source_path {
            self.request_remote_viewer_preview(&remote_path, &path, request_id);
        } else {
            self.request_viewer_preview(&path, request_id);
        }
    }

    fn remote_cache_target(&mut self, name: &str) -> Result<PathBuf, String> {
        if self.remote_cache_dir.is_none() {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let dir = std::env::temp_dir()
                .join(format!("spearmint-remote-{}-{nanos}", std::process::id()));
            std::fs::create_dir_all(&dir)
                .map_err(|err| format!("リモート閲覧用フォルダを作成できません: {err}"))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
            }
            self.remote_cache_dir = Some(dir);
        }
        self.remote_cache_counter = self.remote_cache_counter.wrapping_add(1);
        let dir = self
            .remote_cache_dir
            .as_ref()
            .expect("remote cache directory was just initialized")
            .join(self.remote_cache_counter.to_string());
        std::fs::create_dir_all(&dir)
            .map_err(|err| format!("リモート閲覧用フォルダを作成できません: {err}"))?;
        // Each download has its own directory, so the cache filename only
        // needs the original extension (used by preview_file to choose a
        // decoder). The fixed prefix also avoids Windows reserved names and
        // NAME_MAX overflow for long remote filenames.
        let extension: String = if let Some(format) = archive::format_for(Path::new(name)) {
            format.extension().to_owned()
        } else {
            std::path::Path::new(name)
                .extension()
                .and_then(|ext| ext.to_str())
                .unwrap_or_default()
                .chars()
                .filter(|ch| ch.is_ascii_alphanumeric())
                .take(16)
                .collect()
        };
        let filename = if extension.is_empty() {
            "item".to_owned()
        } else {
            format!("item.{extension}")
        };
        Ok(dir.join(filename))
    }

    fn open_remote_viewer(&mut self, remote_path: PathBuf, name: String) {
        let cache_path = match self.remote_cache_target(&name) {
            Ok(path) => path,
            Err(err) => {
                self.show_alert("リモートファイルを閲覧できません", err);
                return;
            }
        };
        self.open_viewer_from(cache_path, name, Some(remote_path));
    }

    fn open_remote_archive(&mut self, side: Side, remote_path: PathBuf, name: String) {
        if self.remote_archive_pending.is_some() {
            self.show_toast("別のリモート書庫をダウンロード中です", false);
            return;
        }
        let cache_path = match self.remote_cache_target(&name) {
            Ok(path) => path,
            Err(err) => {
                self.show_alert("リモート書庫を開けません", err);
                return;
            }
        };
        self.remote_archive_seq = self.remote_archive_seq.wrapping_add(1).max(1);
        let request_id = self.remote_archive_seq;
        self.remote_archive_pending = Some(RemoteArchivePending {
            request_id,
            side,
            remote_path: remote_path.clone(),
            cache_path: cache_path.clone(),
            name: name.clone(),
        });
        self.show_toast(
            format!("リモート書庫をダウンロードしています… {name}"),
            false,
        );
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        thread::spawn(move || {
            let result = remote::download_file_to(&remote_path, &cache_path);
            let _ = tx.send(AppEvent::RemoteArchiveReady { request_id, result });
            ctx.request_repaint();
        });
    }

    fn handle_remote_archive_ready(&mut self, request_id: u64, result: Result<(), String>) {
        if self
            .remote_archive_pending
            .as_ref()
            .is_none_or(|pending| pending.request_id != request_id)
        {
            return;
        }
        let Some(pending) = self.remote_archive_pending.take() else {
            return;
        };
        if let Err(err) = result {
            self.show_alert("リモート書庫を開けません", err);
            return;
        }
        let Some(root) = archive::remote_archive_root(&pending.cache_path, &pending.remote_path)
        else {
            self.show_alert(
                "リモート書庫を開けません",
                format!("対応していない書庫形式です: {}", pending.name),
            );
            return;
        };
        self.navigate(pending.side, root, None);
        self.show_toast(
            format!("リモート書庫を開いています… {}", pending.name),
            false,
        );
    }

    fn request_viewer_preview(&self, path: &Path, request_id: u64) {
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let path = path.to_path_buf();
        thread::spawn(move || {
            let result = fs::preview_file(&path);
            let _ = tx.send(AppEvent::ViewerReady { request_id, result });
            ctx.request_repaint();
        });
    }

    fn request_remote_viewer_preview(&self, remote: &Path, cache: &Path, request_id: u64) {
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let remote = remote.to_path_buf();
        let cache = cache.to_path_buf();
        thread::spawn(move || {
            let result = remote::download_file_to(&remote, &cache).and_then(|_| {
                fs::preview_file(&cache)
                    .map_err(|err| format!("ダウンロードしたファイルを表示できません: {err}"))
            });
            let _ = tx.send(AppEvent::ViewerReady { request_id, result });
            ctx.request_repaint();
        });
    }

    fn handle_viewer_ready(&mut self, request_id: u64, result: Result<Preview, String>) {
        let ctx = self.ctx.clone();
        let palette = self.palette;
        let Some(Modal::Viewer(viewer)) = self.modal.as_mut() else {
            return;
        };
        if viewer.request_id != request_id {
            return;
        }
        let mut text_job = None;
        let mut start_video = false;
        let content = match result {
            Ok(Preview::Text(text)) => {
                text_job = text_layout(&text.text, palette.text, None);
                ViewerContent::Text(text)
            }
            Ok(Preview::Binary(binary)) => ViewerContent::Binary(ViewerBinary::new(binary)),
            Ok(Preview::Image(image)) => {
                let color = egui::ColorImage::from_rgba_unmultiplied(
                    [image.width as usize, image.height as usize],
                    &image.pixels,
                );
                let texture = ctx.load_texture(
                    format!("spearmint-viewer-{request_id}"),
                    color,
                    egui::TextureOptions::LINEAR,
                );
                ViewerContent::Image(ViewerImage {
                    texture,
                    width: image.width as usize,
                    height: image.height as usize,
                    file_size: image.size,
                    format: image.format,
                    exif: image.exif,
                })
            }
            Ok(Preview::Pdf(pdf)) => {
                let color = egui::ColorImage::from_rgba_unmultiplied(
                    [pdf.page.width, pdf.page.height],
                    &pdf.page.pixels,
                );
                let texture = ctx.load_texture(
                    format!("spearmint-pdf-{request_id}"),
                    color,
                    egui::TextureOptions::LINEAR,
                );
                ViewerContent::Pdf(PdfViewer {
                    texture,
                    width: pdf.page.width,
                    height: pdf.page.height,
                    page_index: pdf.page.page_index,
                    page_count: pdf.page.page_count,
                    file_size: pdf.file_size,
                    data: pdf.data,
                    pending: None,
                    error: None,
                    search_text: None,
                })
            }
            Ok(Preview::Video(info)) => {
                start_video = true;
                ViewerContent::Video(ViewerVideo {
                    info,
                    texture: None,
                    position: Duration::ZERO,
                    paused: false,
                    finished: false,
                    scrub: None,
                })
            }
            Err(err) => ViewerContent::Failed(err),
        };
        viewer.content = content;
        viewer.text_galley = text_job.map(|job| ctx.fonts_mut(|fonts| fonts.layout_job(job)));
        viewer.text_job_width = None;
        viewer.text_line_starts = viewer
            .text_galley
            .as_ref()
            .map(|galley| text_line_starts(galley))
            .unwrap_or_default();
        viewer.markdown_preview = false;
        viewer.markdown_cache = Rc::new(RefCell::new(egui_commonmark::CommonMarkCache::default()));
        viewer.scroll_x = 0.0;
        viewer.scroll_y = 0.0;
        viewer.max_scroll_x = 0.0;
        viewer.max_scroll_y = 0.0;
        viewer.scroll_dirty = true;
        viewer.scroll_to_bottom = false;
        viewer.fit = true;
        viewer.zoom = 1.0;
        viewer.fit_scale = 0.0;
        viewer.image_rotation = 0;
        self.ctx.request_repaint();
        if start_video {
            self.start_viewer_video(request_id);
        }
    }

    fn request_viewer_pdf_page(&mut self, page_index: usize) {
        let request_id = self.next_job_id;
        self.next_job_id += 1;
        let data = {
            let Some(Modal::Viewer(viewer)) = self.modal.as_mut() else {
                return;
            };
            let ViewerContent::Pdf(pdf) = &mut viewer.content else {
                return;
            };
            if page_index >= pdf.page_count {
                return;
            }
            pdf.pending = Some(PdfPageRequest {
                request_id,
                page_index,
            });
            pdf.error = None;
            pdf.data.clone()
        };
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        thread::spawn(move || {
            let result = fs::render_pdf_page(data, page_index);
            let _ = tx.send(AppEvent::PdfPageReady {
                request_id,
                page_index,
                result,
            });
            ctx.request_repaint();
        });
        self.ctx.request_repaint();
    }

    fn handle_pdf_page_ready(
        &mut self,
        request_id: u64,
        page_index: usize,
        result: Result<fs::PdfPagePreview, String>,
    ) {
        let ctx = self.ctx.clone();
        let error = {
            let Some(Modal::Viewer(viewer)) = self.modal.as_mut() else {
                return;
            };
            let viewer_request_id = viewer.request_id;
            let ViewerContent::Pdf(pdf) = &mut viewer.content else {
                return;
            };
            if !pdf.pending.is_some_and(|pending| {
                pending.request_id == request_id && pending.page_index == page_index
            }) {
                return;
            }
            pdf.pending = None;
            match result {
                Ok(page) => {
                    let color = egui::ColorImage::from_rgba_unmultiplied(
                        [page.width, page.height],
                        &page.pixels,
                    );
                    let texture = ctx.load_texture(
                        format!("spearmint-pdf-{viewer_request_id}-{page_index}"),
                        color,
                        egui::TextureOptions::LINEAR,
                    );
                    pdf.texture = texture;
                    pdf.width = page.width;
                    pdf.height = page.height;
                    pdf.page_index = page.page_index;
                    pdf.page_count = page.page_count;
                    pdf.error = None;
                    viewer.fit_scale = 0.0;
                    viewer.scroll_x = 0.0;
                    viewer.scroll_y = 0.0;
                    viewer.scroll_dirty = true;
                    viewer.scroll_to_bottom = false;
                    None
                }
                Err(err) => {
                    pdf.error = Some(err.clone());
                    Some(err)
                }
            }
        };
        if let Some(err) = error {
            self.show_toast(err, true);
        }
        ctx.request_repaint();
    }

    fn start_viewer_video(&mut self, request_id: u64) {
        self.stop_viewer_video();
        let (path, info) = {
            let Some(Modal::Viewer(viewer)) = self.modal.as_ref() else {
                return;
            };
            if viewer.request_id != request_id {
                return;
            }
            let ViewerContent::Video(video) = &viewer.content else {
                return;
            };
            (viewer.path.clone(), video.info.clone())
        };
        if self.audio_playback.is_some() {
            self.stop_audio_playback();
        }
        self.begin_viewer_video_at(request_id, &path, &info, Duration::ZERO, false);
    }

    /// Start a fresh decoder (and audio when playing) at `target`. The caller
    /// has already stopped any previous playback.
    fn begin_viewer_video_at(
        &mut self,
        request_id: u64,
        path: &Path,
        info: &crate::video::VideoInfo,
        target: Duration,
        paused: bool,
    ) {
        let target = info
            .duration
            .map(|duration| target.min(duration))
            .unwrap_or(target);
        let at_end = info.duration.is_some_and(|duration| target >= duration);
        {
            let Some(Modal::Viewer(viewer)) = self.modal.as_mut() else {
                return;
            };
            if viewer.request_id != request_id {
                return;
            }
            let ViewerContent::Video(video) = &mut viewer.content else {
                return;
            };
            video.position = target;
            video.paused = paused && !at_end;
            video.finished = at_end;
            video.scrub = None;
        }
        self.ctx.request_repaint();
        if at_end {
            return;
        }
        match crate::video::VideoDecoder::spawn(path, self.ctx.clone(), target, paused) {
            Ok(decoder) => {
                self.viewer_video = Some(ViewerVideoPlayback {
                    request_id,
                    decoder,
                    start_offset: target,
                    paused,
                });
            }
            Err(err) => {
                if let Some(Modal::Viewer(viewer)) = self.modal.as_mut() {
                    if viewer.request_id == request_id {
                        viewer.content = ViewerContent::Failed(err);
                    }
                }
                return;
            }
        }
        if !paused && info.has_audio {
            self.start_viewer_video_audio_at(path, info.duration, target);
        }
    }

    fn start_viewer_video_audio_at(
        &mut self,
        path: &Path,
        duration: Option<Duration>,
        start_at: Duration,
    ) {
        if let Ok(plugin::AudioStart::Managed(audio)) =
            plugin::start_audio_from(path, duration, false, false, start_at)
        {
            let plugin::ManagedAudio {
                player: _,
                child,
                fade_out,
            } = audio;
            self.viewer_video_audio = Some(ViewerVideoAudio {
                fade_out,
                child: Some(child),
            });
        }
    }

    fn stop_viewer_video(&mut self) {
        if let Some(mut playback) = self.viewer_video.take() {
            playback.decoder.stop();
        }
        self.stop_viewer_video_audio(false);
    }

    /// Kill the current audio promptly (used for pausing, seeks, and
    /// restarts). Paused playback has no running audio process.
    fn stop_viewer_video_audio_immediate(&mut self) {
        let Some(mut audio) = self.viewer_video_audio.take() else {
            return;
        };
        if let Some(mut child) = audio.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// Stop audio when closing or quitting. When exiting while playing, fade
    /// the stream before terminating it; normal cleanup kills immediately.
    fn stop_viewer_video_audio(&mut self, wait_for_fade: bool) {
        let Some(mut audio) = self.viewer_video_audio.take() else {
            return;
        };
        let Some(mut child) = audio.child.take() else {
            return;
        };
        let already_exited = matches!(child.try_wait(), Ok(Some(_)) | Err(_));
        if already_exited {
            return;
        }
        if !wait_for_fade {
            if let Some(fade_out) = &audio.fade_out {
                fade_out.store(true, Ordering::Relaxed);
                // Detach only the reaper; the audio owner is gone, so this pid
                // will never receive another pause/resume signal.
                thread::spawn(move || {
                    let _ = child.wait();
                });
            } else {
                let _ = child.kill();
                let _ = child.wait();
            }
            return;
        }
        if let Some(fade_out) = &audio.fade_out {
            fade_out.store(true, Ordering::Relaxed);
            let deadline = Instant::now() + Duration::from_millis(2500);
            let mut exited = false;
            while Instant::now() < deadline {
                match child.try_wait() {
                    Ok(Some(_)) => {
                        exited = true;
                        break;
                    }
                    Ok(None) => thread::sleep(Duration::from_millis(5)),
                    Err(_) => break,
                }
            }
            if exited {
                return;
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    }

    fn poll_viewer_video_audio(&mut self) {
        let remove = match self.viewer_video_audio.as_mut() {
            Some(audio) => match audio.child.as_mut() {
                Some(child) => match child.try_wait() {
                    Ok(Some(_)) => true,
                    Ok(None) => false,
                    Err(_) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        true
                    }
                },
                None => true,
            },
            None => false,
        };
        if remove {
            self.viewer_video_audio = None;
        }
    }

    fn finish_viewer_video_before_exit(&mut self) {
        if let Some(mut playback) = self.viewer_video.take() {
            playback.decoder.stop();
        }
        self.stop_viewer_video_audio(true);
    }

    fn toggle_viewer_video_pause(&mut self) {
        let ctx = self.ctx.clone();
        let (request_id, finished, paused, position, path, info) = match self.modal.as_ref() {
            Some(Modal::Viewer(viewer)) => {
                let ViewerContent::Video(video) = &viewer.content else {
                    return;
                };
                (
                    viewer.request_id,
                    video.finished,
                    video.paused,
                    video.position,
                    viewer.path.clone(),
                    video.info.clone(),
                )
            }
            _ => return,
        };
        if finished {
            if let Some(mut playback) = self.viewer_video.take() {
                playback.decoder.stop();
            }
            self.stop_viewer_video_audio_immediate();
            self.begin_viewer_video_at(request_id, &path, &info, Duration::ZERO, false);
            return;
        }
        if paused {
            // Resume at the displayed frame's timestamp with a fresh decoder
            // and audio stream. This avoids ffmpeg -re catching up in a burst
            // after a suspended process and keeps audio aligned with video.
            if let Some(mut playback) = self.viewer_video.take() {
                playback.decoder.stop();
            }
            self.stop_viewer_video_audio_immediate();
            self.begin_viewer_video_at(request_id, &path, &info, position, false);
            return;
        }
        // Pause: discard the live decoder and audio immediately. The current
        // texture and frame timestamp stay on screen until playback resumes.
        if let Some(mut playback) = self.viewer_video.take() {
            playback.decoder.stop();
        }
        self.stop_viewer_video_audio_immediate();
        if let Some(Modal::Viewer(viewer)) = self.modal.as_mut() {
            if viewer.request_id == request_id {
                if let ViewerContent::Video(video) = &mut viewer.content {
                    video.paused = true;
                    video.scrub = None;
                }
            }
        }
        ctx.request_repaint();
    }

    fn seek_viewer_video(&mut self, target: Duration) {
        let (request_id, was_paused, path, info) = match self.modal.as_ref() {
            Some(Modal::Viewer(viewer)) => {
                let ViewerContent::Video(video) = &viewer.content else {
                    return;
                };
                (
                    viewer.request_id,
                    video.paused && !video.finished,
                    viewer.path.clone(),
                    video.info.clone(),
                )
            }
            _ => return,
        };
        if self
            .viewer_video
            .as_ref()
            .is_some_and(|playback| playback.request_id != request_id)
        {
            return;
        }
        if let Some(mut playback) = self.viewer_video.take() {
            playback.decoder.stop();
        }
        self.stop_viewer_video_audio_immediate();
        self.begin_viewer_video_at(request_id, &path, &info, target, was_paused);
    }

    fn poll_viewer_video(&mut self, ctx: &egui::Context) {
        self.poll_viewer_video_audio();
        let active_video = matches!(
            self.modal.as_ref(),
            Some(Modal::Viewer(viewer)) if matches!(viewer.content, ViewerContent::Video(_))
        );
        if !active_video {
            if self.viewer_video.is_some() || self.viewer_video_audio.is_some() {
                self.stop_viewer_video();
            }
            return;
        }
        let Some((request_id, preview)) = self
            .viewer_video
            .as_ref()
            .map(|playback| (playback.request_id, playback.paused))
        else {
            return;
        };
        let mut frame = None;
        let mut finished = false;
        let mut error = None;
        if let Some(playback) = self.viewer_video.as_ref() {
            while let Some(message) = playback.decoder.try_next() {
                match message {
                    crate::video::VideoMessage::Frame { pixels, index } => {
                        frame = Some((
                            pixels,
                            crate::video::frame_timestamp(playback.start_offset, index),
                        ));
                    }
                    crate::video::VideoMessage::Finished => finished = true,
                    crate::video::VideoMessage::Error(err) => error = Some(err),
                }
            }
        }
        if frame.is_none() && !finished && error.is_none() {
            return;
        }
        let ended = finished || error.is_some();
        // A paused seek uses a decoder that emits just its first frame. Once
        // that frame is installed, stop the decoder and keep the texture as a
        // still preview while paused.
        let preview_ready = preview && frame.is_some();
        if let Some(Modal::Viewer(viewer)) = self.modal.as_mut() {
            if viewer.request_id == request_id {
                if let Some(err) = error {
                    viewer.content = ViewerContent::Failed(err);
                } else if let ViewerContent::Video(video) = &mut viewer.content {
                    if let Some((pixels, timestamp)) = frame {
                        video.position = video
                            .info
                            .duration
                            .map(|duration| timestamp.min(duration))
                            .unwrap_or(timestamp);
                        let image = egui::ColorImage::from_rgba_unmultiplied(
                            [crate::video::FRAME_WIDTH, crate::video::FRAME_HEIGHT],
                            &pixels,
                        );
                        if let Some(texture) = &mut video.texture {
                            texture.set(image, egui::TextureOptions::LINEAR);
                        } else {
                            video.texture = Some(ctx.load_texture(
                                format!("spearmint-video-{request_id}"),
                                image,
                                egui::TextureOptions::LINEAR,
                            ));
                        }
                    }
                    if finished {
                        video.finished = true;
                        video.paused = false;
                        video.scrub = None;
                        if let Some(duration) = video.info.duration {
                            video.position = duration;
                        }
                    }
                }
            }
        }
        if ended {
            self.stop_viewer_video();
        } else if preview_ready {
            if let Some(mut playback) = self.viewer_video.take() {
                playback.decoder.stop();
            }
        }
        ctx.request_repaint();
    }

    fn step_viewer_image(&mut self, delta: isize) {
        let Some(Modal::Viewer(viewer)) = self.modal.as_ref() else {
            return;
        };
        let current = viewer
            .source_path
            .clone()
            .unwrap_or_else(|| viewer.path.clone());
        let side = self.active;
        let candidate = {
            let pane = self.pane(side);
            let Some(index) = pane.rows.iter().position(|entry| entry.path == current) else {
                return;
            };
            adjacent_image_index(&pane.rows, index, delta).map(|next| {
                let entry = &pane.rows[next];
                (next, entry.path.clone(), entry.name.clone())
            })
        };
        if let Some((index, path, name)) = candidate {
            self.pane_mut(side).set_cursor(index);
            self.replace_viewer_image(path, name);
        }
    }

    fn replace_viewer_image(&mut self, path: PathBuf, name: String) {
        let is_remote = remote::is_remote(&path);
        let cache_path = if is_remote {
            match self.remote_cache_target(&name) {
                Ok(path) => Some(path),
                Err(err) => {
                    self.show_alert("リモート画像を読み込めません", err);
                    return;
                }
            }
        } else {
            None
        };
        self.viewer_seq = self.viewer_seq.wrapping_add(1).max(1);
        let request_id = self.viewer_seq;
        let Some(Modal::Viewer(viewer)) = self.modal.as_mut() else {
            return;
        };
        if let Some(cache_path) = cache_path {
            viewer.begin_replacement(cache_path.clone(), name, request_id, Some(path.clone()));
            self.request_remote_viewer_preview(&path, &cache_path, request_id);
        } else {
            viewer.begin_replacement(path.clone(), name, request_id, None);
            self.request_viewer_preview(&path, request_id);
        }
        self.ctx.request_repaint();
    }

    fn load_more_binary(&mut self) {
        let Some(Modal::Viewer(viewer)) = self.modal.as_mut() else {
            return;
        };
        let lines = binary_visible_lines(viewer.view_height);
        let ViewerContent::Binary(binary) = &mut viewer.content else {
            return;
        };
        let needed = binary_needed_bytes(binary.offset, lines, binary.size);
        if binary.loading || binary.error.is_some() || binary.covers(needed) {
            return;
        }
        let offset = binary.offset;
        let request_id = viewer.request_id;
        let path = viewer.path.clone();
        binary.loading = true;
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        thread::spawn(move || {
            let result = fs::read_binary_chunk(&path, offset, BINARY_LOAD_CHUNK);
            let _ = tx.send(AppEvent::ViewerBinaryChunk {
                request_id,
                offset,
                result,
            });
            ctx.request_repaint();
        });
        self.ctx.request_repaint();
    }

    fn handle_viewer_binary_chunk(
        &mut self,
        request_id: u64,
        offset: u64,
        result: Result<fs::BinaryChunk, String>,
    ) {
        let Some(Modal::Viewer(viewer)) = self.modal.as_mut() else {
            return;
        };
        if viewer.request_id != request_id {
            return;
        }
        let lines = binary_visible_lines(viewer.view_height);
        let ViewerContent::Binary(binary) = &mut viewer.content else {
            return;
        };
        binary.loading = false;
        match result {
            Ok(chunk) => {
                if chunk.size < offset {
                    binary.error = Some("ファイルが変更されました".to_owned());
                } else if chunk.bytes.is_empty() && offset < chunk.size {
                    binary.error = Some("続きを読み込めませんでした".to_owned());
                } else {
                    binary.window_start = offset;
                    binary.bytes = chunk.bytes;
                    binary.size = chunk.size;
                    binary.error = None;
                    let max = binary_max_offset(binary.size, lines);
                    if binary.offset > max {
                        binary.offset = max;
                    }
                }
            }
            Err(err) => {
                binary.error = Some(err);
            }
        }
        self.ctx.request_repaint();
    }

    fn viewer_search_step(&mut self, forward: bool, ctx: &egui::Context) {
        let (is_binary, is_pdf) = match self.modal.as_ref() {
            Some(Modal::Viewer(viewer)) => (
                matches!(viewer.content, ViewerContent::Binary(_)),
                matches!(viewer.content, ViewerContent::Pdf(_)),
            ),
            _ => (false, false),
        };
        if is_pdf {
            self.start_pdf_search(forward);
            return;
        }
        if is_binary {
            self.start_binary_search(forward);
            return;
        }
        if let Some(Modal::Viewer(viewer)) = self.modal.as_mut() {
            if matches!(viewer.content, ViewerContent::Text(_)) {
                let line_height = ctx
                    .fonts_mut(|fonts| fonts.row_height(&mono_font(12.5)))
                    .max(1.0);
                apply_text_search(viewer, forward, line_height);
            }
        }
    }

    fn start_pdf_search(&mut self, forward: bool) {
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let load_page = {
            let Some(Modal::Viewer(viewer)) = self.modal.as_mut() else {
                return;
            };
            let ViewerContent::Pdf(pdf) = &mut viewer.content else {
                return;
            };
            viewer.search.pdf_forward = forward;
            if viewer.search.query.is_empty() {
                viewer.search.pdf_query.clear();
                viewer.search.pdf_matches.clear();
                viewer.search.pdf_current = None;
                viewer.search.status = Some("検索文字列を入力してください".to_owned());
                viewer.search.error = true;
                None
            } else if pdf.search_text.is_none() {
                if viewer.search.pdf_query != viewer.search.query {
                    viewer.search.pdf_query = viewer.search.query.clone();
                    viewer.search.pdf_matches.clear();
                    viewer.search.pdf_current = None;
                }
                if !viewer.search.searching {
                    viewer.search.seq = viewer.search.seq.wrapping_add(1);
                    let seq = viewer.search.seq;
                    viewer.search.searching = true;
                    viewer.search.status = Some("PDF の文字を抽出中…".to_owned());
                    viewer.search.error = false;
                    let request_id = viewer.request_id;
                    let data = pdf.data.clone();
                    thread::spawn(move || {
                        let result = fs::extract_pdf_text(data);
                        let _ = tx.send(AppEvent::ViewerPdfTextReady {
                            request_id,
                            seq,
                            result,
                        });
                        ctx.request_repaint();
                    });
                }
                None
            } else {
                apply_pdf_search(viewer, forward)
            }
        };
        if let Some(page_index) = load_page {
            self.request_viewer_pdf_page(page_index);
        }
        self.ctx.request_repaint();
    }

    fn handle_viewer_pdf_text_ready(
        &mut self,
        request_id: u64,
        seq: u64,
        result: Result<Vec<fs::PdfTextPage>, String>,
    ) {
        let load_page = {
            let Some(Modal::Viewer(viewer)) = self.modal.as_mut() else {
                return;
            };
            if viewer.request_id != request_id
                || viewer.search.seq != seq
                || !viewer.search.searching
            {
                return;
            }
            let ViewerContent::Pdf(pdf) = &mut viewer.content else {
                return;
            };
            viewer.search.searching = false;
            match result {
                Ok(pages) => {
                    pdf.search_text = Some(Arc::new(pages));
                }
                Err(err) => {
                    viewer.search.pdf_query = viewer.search.query.clone();
                    viewer.search.status = Some(err);
                    viewer.search.error = true;
                    self.ctx.request_repaint();
                    return;
                }
            }
            // The query may have changed while extraction was running, and
            // even an unchanged query has no match list yet.
            viewer.search.pdf_query.clear();
            let forward = viewer.search.pdf_forward;
            apply_pdf_search(viewer, forward)
        };
        if let Some(page_index) = load_page {
            self.request_viewer_pdf_page(page_index);
        }
        self.ctx.request_repaint();
    }

    fn start_binary_search(&mut self, forward: bool) {
        let is_binary = matches!(
            self.modal.as_ref(),
            Some(Modal::Viewer(viewer)) if matches!(viewer.content, ViewerContent::Binary(_))
        );
        if !is_binary {
            return;
        }
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let Some(Modal::Viewer(viewer)) = self.modal.as_mut() else {
            return;
        };
        let ViewerContent::Binary(binary) = &viewer.content else {
            return;
        };
        let query = viewer.search.query.clone();
        if query.is_empty() {
            viewer.search.binary_query.clear();
            viewer.search.binary_last_match = None;
            if viewer.search.searching {
                viewer.search.seq = viewer.search.seq.wrapping_add(1);
                viewer.search.searching = false;
            }
            viewer.search.status = Some("検索文字列を入力してください".to_owned());
            viewer.search.error = true;
            return;
        }
        if viewer.search.searching && viewer.search.binary_query == query {
            return;
        }
        if viewer.search.binary_query != query {
            viewer.search.binary_query = query.clone();
            viewer.search.binary_last_match = None;
        }
        let anchor = match viewer.search.binary_last_match {
            Some(last) if forward => last.saturating_add(query.len() as u64),
            Some(last) => last,
            None => binary.offset,
        };
        let size = binary.size;
        viewer.search.seq = viewer.search.seq.wrapping_add(1);
        let seq = viewer.search.seq;
        viewer.search.searching = true;
        viewer.search.status = Some("検索中…".to_owned());
        viewer.search.error = false;
        let request_id = viewer.request_id;
        let path = viewer.path.clone();
        let ctx_thread = ctx.clone();
        thread::spawn(move || {
            let result = fs::search_binary(&path, &query, anchor, size, forward);
            let _ = tx.send(AppEvent::ViewerBinarySearch {
                request_id,
                seq,
                result,
            });
            ctx_thread.request_repaint();
        });
        ctx.request_repaint();
    }

    fn handle_viewer_binary_search(
        &mut self,
        request_id: u64,
        seq: u64,
        result: Result<Option<u64>, String>,
    ) {
        let Some(Modal::Viewer(viewer)) = self.modal.as_mut() else {
            return;
        };
        if viewer.request_id != request_id {
            return;
        }
        let ViewerContent::Binary(binary) = &mut viewer.content else {
            return;
        };
        if viewer.search.seq != seq {
            return;
        }
        viewer.search.searching = false;
        if viewer.search.binary_query != viewer.search.query {
            viewer.search.binary_last_match = None;
            viewer.search.status = None;
            viewer.search.error = false;
            return;
        }
        match result {
            Ok(Some(offset)) => {
                viewer.search.binary_last_match = Some(offset);
                binary.offset = (offset / 16) * 16;
                viewer.search.status = Some(format!("0x{offset:08x} で一致"));
                viewer.search.error = false;
            }
            Ok(None) => {
                viewer.search.binary_last_match = None;
                viewer.search.status = Some("見つかりません".to_owned());
                viewer.search.error = true;
            }
            Err(err) => {
                viewer.search.status = Some(err);
                viewer.search.error = true;
            }
        }
        self.ctx.request_repaint();
    }

    fn copy_current_path(&mut self) {
        let text = pane_path_for_clipboard(self.active_pane());
        self.ctx.copy_text(text);
        self.show_toast("カレントパスをコピーしました", false);
    }

    fn copy_current_file_path(&mut self) {
        let Some(text) = current_file_path_for_clipboard(self.active_pane()) else {
            self.show_toast("コピーする項目がありません", false);
            return;
        };
        self.ctx.copy_text(text);
        self.show_toast("フルパスをコピーしました", false);
    }

    fn do_edit(&mut self) {
        if remote::is_remote(&self.active_pane().path) {
            self.show_toast(
                "SSH / SCP モードでは編集できません（閲覧は V / Enter）",
                false,
            );
            return;
        }
        if archive::is_virtual(&self.active_pane().path) {
            self.show_toast("書庫内は読み取り専用です（閲覧は V / Enter）", false);
            return;
        }
        let Some(entry) = self.active_pane().current_real().cloned() else {
            self.show_toast("編集する項目がありません", false);
            return;
        };
        if !matches!(entry.kind, EntryKind::File | EntryKind::Symlink) {
            self.show_toast("通常のファイルだけ編集できます", false);
            return;
        }
        if !self.config.external_editor.trim().is_empty() {
            if let Err(err) = fs::open_external_editor(&self.config.external_editor, &entry.path) {
                self.show_alert("外部エディタを起動できません", err);
            }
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

    fn open_compress_modal(&mut self) {
        if self.active_job.is_some() {
            self.show_toast("別の転送が完了するまでお待ちください", true);
            return;
        }
        if self.archive_job.is_some() {
            self.show_toast("別の圧縮が完了するまでお待ちください", true);
            return;
        }
        if remote::is_remote(&self.active_pane().path) {
            self.show_toast("SSH / SCP モードでは圧縮できません", false);
            return;
        }
        let pane = self.active_pane();
        if archive::is_virtual(&pane.path) {
            self.show_toast("書庫内の項目は圧縮できません", false);
            return;
        }
        let targets = pane.targets();
        if targets.is_empty() {
            self.show_toast("圧縮する項目がありません", false);
            return;
        }
        let dest = pane.path.clone();
        let origin = self.active;
        let format = archive::CompressionFormat::Zip;
        let name = archive::default_archive_name(&targets, &dest, format);
        self.open_modal(Modal::ArchiveCreate {
            format,
            name,
            dest,
            origin,
            targets,
            error: None,
            focus: true,
        });
    }

    fn set_archive_error(&mut self, message: impl Into<String>) {
        if let Some(Modal::ArchiveCreate { error, .. }) = self.modal.as_mut() {
            *error = Some(message.into());
        }
    }

    fn set_archive_format(&mut self, format: archive::CompressionFormat) {
        if let Some(Modal::ArchiveCreate {
            format: current,
            name,
            error,
            ..
        }) = self.modal.as_mut()
        {
            if *current != format {
                *name = archive::display_archive_name(name, format);
                *current = format;
                *error = None;
            }
        }
    }

    fn submit_archive(&mut self) {
        if self.active_job.is_some() {
            self.set_archive_error("別の転送が完了するまでお待ちください");
            return;
        }
        if self.archive_job.is_some() {
            self.set_archive_error("別の圧縮が完了するまでお待ちください");
            return;
        }
        let Some(Modal::ArchiveCreate {
            format,
            name,
            dest,
            origin,
            targets,
            ..
        }) = self.modal.as_ref()
        else {
            return;
        };
        let format = *format;
        let raw_name = name.clone();
        let dest = dest.clone();
        let origin = *origin;
        let targets = targets.clone();
        let normalized = match archive::normalize_archive_name(&raw_name, format) {
            Ok(name) => name,
            Err(err) => {
                self.set_archive_error(err);
                return;
            }
        };
        if let Some(Modal::ArchiveCreate { name, error, .. }) = self.modal.as_mut() {
            *name = normalized.clone();
            *error = None;
        }
        if archive::is_virtual(&dest) {
            self.set_archive_error("書庫内にはアーカイブを作成できません");
            return;
        }
        if remote::is_remote(&dest) {
            self.set_archive_error("SSH / SCP モードではアーカイブを作成できません");
            return;
        }
        let output = dest.join(&normalized);
        if std::fs::symlink_metadata(&output).is_ok() {
            self.set_archive_error(format!("同じ名前のファイルが既にあります: {normalized}"));
            return;
        }
        let job_id = self.next_job_id;
        self.next_job_id += 1;
        let cancel = Arc::new(AtomicBool::new(false));
        self.archive_job = Some(ArchiveJob {
            id: job_id,
            origin,
            output: output.clone(),
            cancel: cancel.clone(),
            cancel_requested: false,
        });
        self.archive_progress = Some(TransferProgress {
            phase: fs::TransferPhase::Scanning,
            current: String::new(),
            items_done: 0,
            items_total: 0,
            bytes_done: 0,
            bytes_total: 0,
        });
        self.fs_refresh_due = [None, None];
        self.open_modal(Modal::ArchiveProgress { format });

        let tx = self.tx.clone();
        let tx_progress = self.tx.clone();
        let ctx = self.ctx.clone();
        let ctx_progress = self.ctx.clone();
        thread::spawn(move || {
            let result =
                archive::create_archive(format, &targets, &output, &cancel, move |progress| {
                    let _ = tx_progress.send(AppEvent::ArchiveProgress { job_id, progress });
                    ctx_progress.request_repaint();
                });
            let _ = tx.send(AppEvent::ArchiveDone { job_id, result });
            ctx.request_repaint();
        });
    }

    fn handle_archive_done(
        &mut self,
        job_id: u64,
        result: Result<archive::ArchiveOutcome, String>,
    ) {
        if !self
            .archive_job
            .as_ref()
            .is_some_and(|job| job.id == job_id)
        {
            return;
        }
        let Some(job) = self.archive_job.take() else {
            return;
        };
        self.archive_progress = None;
        if matches!(self.modal, Some(Modal::ArchiveProgress { .. })) {
            self.modal = None;
        }
        match result {
            Ok(archive::ArchiveOutcome::Done {
                files,
                dirs,
                bytes,
                skipped,
            }) => {
                self.pane_mut(job.origin).clear_marks();
                let name = job
                    .output
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| job.output.display().to_string());
                let mut detail = format!("{files} ファイル");
                if dirs > 0 {
                    detail.push_str(&format!("・{dirs} フォルダ"));
                }
                detail.push_str(&format!("・{}", format_size(bytes)));
                let mut message = format!("{name} を作成しました（{detail}）");
                if skipped > 0 {
                    message.push_str(&format!("（{skipped} 件スキップ）"));
                }
                self.show_toast(message, false);
                let output_parent = job.output.parent().map(Path::to_path_buf);
                if output_parent.as_deref() == Some(self.pane(job.origin).path.as_path()) {
                    self.pending_focus = Some((job.origin, job.output.clone()));
                    self.refresh_pane(job.origin);
                } else {
                    self.refresh_both();
                }
            }
            Ok(archive::ArchiveOutcome::Cancelled) => {
                self.show_toast("圧縮を中止しました", false);
                self.refresh_both();
            }
            Err(err) => {
                self.show_alert("圧縮できません", err);
                self.refresh_both();
            }
        }
    }

    fn do_transfer(&mut self, op: TransferOp) {
        if self.active_job.is_some() {
            self.show_toast("別の転送が完了するまでお待ちください", true);
            return;
        }
        if self.archive_job.is_some() {
            self.show_toast("圧縮が完了するまでお待ちください", true);
            return;
        }
        let active_remote = remote::is_remote(&self.active_pane().path);
        let other_remote = remote::is_remote(&self.pane(self.active.other()).path);
        if op == TransferOp::Move && (active_remote || other_remote) {
            self.show_toast(
                "SSH / SCP モードでは移動できません（C のアップロード / ダウンロードのみ）",
                false,
            );
            return;
        }
        if active_remote && other_remote {
            self.show_toast("リモート同士のコピーには対応していません", false);
            return;
        }
        if archive::is_virtual(&self.active_pane().path) {
            self.show_toast("書庫内の項目はコピー・移動できません", false);
            return;
        }
        if archive::is_virtual(&self.pane(self.active.other()).path) {
            self.show_toast("書庫内へはコピー・移動できません", false);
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
        if self.archive_job.is_some() {
            self.show_toast("圧縮が完了するまでお待ちください", true);
            return;
        }
        let direction = match remote_transfer_direction(&sources, &dest) {
            Ok(direction) => direction,
            Err(err) => {
                self.show_alert("コピーできません", err);
                return;
            }
        };
        if let Some(direction) = direction {
            if op != TransferOp::Copy {
                self.show_toast("SSH / SCP モードでは移動できません", false);
                return;
            }
            let conflicts = match self.remote_transfer_conflicts(direction, &sources, &dest) {
                Ok(conflicts) => conflicts,
                Err(err) => {
                    self.show_alert("コピーできません", err);
                    return;
                }
            };
            if !conflicts.is_empty() {
                self.open_modal(Modal::Conflict {
                    op,
                    sources,
                    dest,
                    origin,
                    conflicts,
                });
            } else {
                self.start_transfer(op, sources, dest, origin, false);
            }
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

    fn remote_transfer_conflicts(
        &self,
        direction: remote::Direction,
        sources: &[PathBuf],
        dest: &Path,
    ) -> Result<Vec<String>, String> {
        let mut conflicts = Vec::new();
        match direction {
            remote::Direction::Upload => {
                let dest_side = [Side::Left, Side::Right]
                    .into_iter()
                    .find(|side| self.pane(*side).path == dest)
                    .ok_or_else(|| "アップロード先のリモートペインが見つかりません".to_owned())?;
                let pane = self.pane(dest_side);
                if !pane.loaded || pane.loading {
                    return Err("アップロード先の一覧を取得してから操作してください".to_owned());
                }
                let existing: HashSet<&str> = pane
                    .entries
                    .iter()
                    .filter(|entry| !entry.parent_link)
                    .map(|entry| entry.name.as_str())
                    .collect();
                for source in sources {
                    if archive::is_virtual(source) {
                        return Err("書庫内の項目はアップロードできません".to_owned());
                    }
                    let name = source.file_name().ok_or_else(|| {
                        format!("この項目はアップロードできません: {}", source.display())
                    })?;
                    if existing.contains(name.to_string_lossy().as_ref()) {
                        conflicts.push(name.to_string_lossy().into_owned());
                    }
                }
            }
            remote::Direction::Download => {
                if archive::is_virtual(dest) {
                    return Err("書庫内へはダウンロードできません".to_owned());
                }
                if !dest.is_dir() {
                    return Err(format!(
                        "ダウンロード先がフォルダではありません: {}",
                        dest.display()
                    ));
                }
                for source in sources {
                    let name = remote::download_file_name(source)?;
                    if std::fs::symlink_metadata(dest.join(&name)).is_ok() {
                        conflicts.push(name);
                    }
                }
            }
        }
        Ok(conflicts)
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
        if self.archive_job.is_some() {
            self.show_toast("圧縮が完了するまでお待ちください", true);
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

        let direction = if remote::is_remote(&dest) {
            Some(remote::Direction::Upload)
        } else if sources
            .first()
            .is_some_and(|source| remote::is_remote(source))
        {
            Some(remote::Direction::Download)
        } else {
            None
        };
        let tx = self.tx.clone();
        let tx_progress = self.tx.clone();
        let ctx = self.ctx.clone();
        let home = self.home.clone();
        let ctx_progress = self.ctx.clone();
        thread::spawn(move || {
            let report = move |progress| {
                let _ = tx_progress.send(AppEvent::TransferProgress { job_id, progress });
                ctx_progress.request_repaint();
            };
            let result = if let Some(direction) = direction {
                remote::transfer(direction, &sources, &dest, skip_conflicts, cancel, report)
            } else {
                fs::transfer(op, &sources, &dest, &home, skip_conflicts, cancel, report)
            };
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

    fn handle_delete_done(
        &mut self,
        side: Option<Side>,
        direct: bool,
        results: Vec<(PathBuf, Result<(), String>)>,
    ) {
        self.pending_delete = false;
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
            self.show_toast(
                if direct {
                    format!("{ok_count} 件を完全に削除しました")
                } else {
                    format!("{ok_count} 件をゴミ箱へ移動しました")
                },
                false,
            );
        } else {
            let mut message = if direct {
                format!("{ok_count} 件を完全に削除しました。\n\n")
            } else {
                format!("{ok_count} 件はゴミ箱へ移動しました。\n\n")
            };
            for (path, err) in failures.iter().take(6) {
                message.push_str(&format!("・{}\n  {}\n", path.display(), err));
            }
            if failures.len() > 6 {
                message.push_str(&format!("…ほか {} 件\n", failures.len() - 6));
            }
            self.show_alert(
                if direct {
                    "一部を削除できませんでした"
                } else {
                    "一部をゴミ箱へ移動できませんでした"
                },
                message,
            );
        }
    }

    fn confirm_delete(&mut self) {
        let Some(Modal::ConfirmDelete { paths, direct }) = self.modal.take() else {
            return;
        };
        let side = self.active;
        self.pending_delete = true;
        self.fs_refresh_due = [None, None];
        self.show_toast(
            if direct {
                "完全に削除しています…"
            } else {
                "ゴミ箱へ移動しています…"
            },
            false,
        );
        let home = self.home.clone();
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        thread::spawn(move || {
            let results = if direct {
                fs::delete_paths(&paths, &home)
            } else {
                fs::trash_paths(&paths, &home)
            };
            let _ = tx.send(AppEvent::DeleteDone {
                side: Some(side),
                direct,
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
        if fs::is_webdav_mount_path(&saved) {
            return home.to_path_buf();
        }
        if saved.is_dir() {
            return fs::absolute_path(&saved).unwrap_or(saved);
        }
        if let Some(parent) = saved.parent().and_then(nearest_existing_dir) {
            return parent;
        }
    }
    home.to_path_buf()
}

fn valid_saved_target_text(target: &str) -> bool {
    !target.is_empty()
        && target.len() <= SAVED_TARGET_MAX_BYTES
        && !target.chars().any(char::is_control)
}

fn saved_network_input_is_valid(target: &str) -> bool {
    if !valid_saved_target_text(target) {
        return false;
    }
    if let Some((_, rest)) = target.split_once("://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        // Never persist credentials embedded as URL userinfo. Such targets
        // are still connected normally, but are not remembered.
        if authority.contains('@') {
            return false;
        }
    }
    true
}

fn normalize_saved_network_targets(values: Vec<String>) -> Vec<String> {
    let mut targets: Vec<String> = Vec::new();
    for value in values {
        let target = value.trim();
        if !saved_network_input_is_valid(target) || targets.iter().any(|item| item == target) {
            continue;
        }
        targets.push(target.to_owned());
        if targets.len() >= SAVED_TARGET_LIMIT {
            break;
        }
    }
    targets
}

fn normalize_saved_remote_targets(values: Vec<String>) -> Vec<String> {
    let mut targets: Vec<String> = Vec::new();
    let mut locations: Vec<remote::RemoteLocation> = Vec::new();
    for value in values {
        let target = value.trim();
        if !valid_saved_target_text(target) {
            continue;
        }
        let Ok(location) = remote::parse_target(target) else {
            continue;
        };
        if locations.contains(&location) {
            continue;
        }
        targets.push(target.to_owned());
        locations.push(location);
        if targets.len() >= SAVED_TARGET_LIMIT {
            break;
        }
    }
    targets
}

fn push_saved_network_target(slot: &mut Vec<String>, input: &str) -> bool {
    let target = input.trim();
    if !saved_network_input_is_valid(target) {
        return false;
    }
    let old = slot.clone();
    slot.retain(|existing| existing.trim() != target);
    slot.insert(0, target.to_owned());
    slot.truncate(SAVED_TARGET_LIMIT);
    *slot != old
}

fn push_saved_remote_target(slot: &mut Vec<String>, input: &str) -> bool {
    let target = input.trim();
    if !valid_saved_target_text(target) {
        return false;
    }
    let Ok(location) = remote::parse_target(target) else {
        return false;
    };
    let old = slot.clone();
    slot.retain(|existing| {
        remote::parse_target(existing.trim())
            .ok()
            .is_none_or(|existing_location| existing_location != location)
    });
    slot.insert(0, target.to_owned());
    slot.truncate(SAVED_TARGET_LIMIT);
    *slot != old
}

fn saved_network_menu_entries(
    remote_targets: &[String],
    network_targets: &[String],
) -> Vec<MenuEntry> {
    let mut entries = Vec::new();
    for target in normalize_saved_remote_targets(remote_targets.to_vec()) {
        entries.push(MenuEntry {
            hint: "保存した SSH / SCP 接続先".to_owned(),
            target: MenuTarget::SavedRemote(target.clone()),
            label: target,
        });
    }
    for target in normalize_saved_network_targets(network_targets.to_vec()) {
        entries.push(MenuEntry {
            hint: "保存したネットワーク接続先".to_owned(),
            target: MenuTarget::SavedNetwork(target.clone()),
            label: target,
        });
    }
    entries
}

/// Whether a location may be kept for later navigation (history, `H`, and
/// Alt+Left/Right). Valid SSH / SCP locations are included; ephemeral WebDAV
/// mounts and remote archive cache paths are not.
fn is_saved_navigation_path(path: &Path) -> bool {
    if archive::is_remote_backed(path) || fs::is_webdav_mount_path(path) {
        return false;
    }
    !remote::is_remote(path) || remote::decode(path).is_some()
}

fn history_menu_entries(pane: &Pane) -> Vec<MenuEntry> {
    pane.history
        .iter()
        .filter(|path| *path != &pane.path)
        .map(|path| MenuEntry {
            label: archive::location_name(path),
            hint: archive::display_location(path),
            target: MenuTarget::Location(path.clone()),
        })
        .collect()
}

fn paths_to_config(paths: &[PathBuf]) -> Vec<String> {
    paths
        .iter()
        .filter(|path| is_saved_navigation_path(path))
        .map(|path| path.to_string_lossy().into_owned())
        .collect()
}

fn paths_from_config(values: &[String]) -> Vec<PathBuf> {
    values
        .iter()
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .filter(|path| is_saved_navigation_path(path))
        .collect()
}

fn history_from_config(values: &[String]) -> Vec<PathBuf> {
    let mut history: Vec<PathBuf> = Vec::new();
    for value in values {
        if value.is_empty() {
            continue;
        }
        let path = PathBuf::from(value);
        if !is_saved_navigation_path(&path) {
            continue;
        }
        if !history.contains(&path) {
            history.push(path);
        }
        if history.len() >= HISTORY_LIMIT {
            break;
        }
    }
    history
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

#[derive(Clone, Copy)]
struct FkeyStyle {
    key_size: f32,
    label_size: f32,
    pad: f32,
    gap: f32,
    key_pad: f32,
    height: f32,
    badge_height: f32,
}

impl FkeyStyle {
    fn new(compact: bool) -> Self {
        if compact {
            Self {
                key_size: 9.0,
                label_size: 11.0,
                pad: 3.0,
                gap: 3.0,
                key_pad: 4.0,
                height: 26.0,
                badge_height: 15.0,
            }
        } else {
            Self {
                key_size: 9.5,
                label_size: 12.0,
                pad: 6.0,
                gap: 5.0,
                key_pad: 8.0,
                height: 28.0,
                badge_height: 17.0,
            }
        }
    }
}

fn fkey_spacing(compact: bool) -> f32 {
    if compact {
        1.5
    } else {
        3.0
    }
}

fn fkey_width(ui: &Ui, key: &str, label: &str, compact: bool) -> f32 {
    let style = FkeyStyle::new(compact);
    let key_font = display_font(style.key_size);
    let label_font = body_font(style.label_size);
    text_width(ui, key, &key_font)
        + style.key_pad
        + style.gap
        + text_width(ui, label, &label_font)
        + style.pad * 2.0
}

fn fnbar_visible(fullscreen: bool, show_key_hints: bool) -> bool {
    !fullscreen && show_key_hints
}

fn fnbar_width(ui: &Ui, compact: bool) -> f32 {
    let count = FunctionKey::ALL.len() + FNBAR_HINTS.len();
    let width: f32 = FunctionKey::ALL
        .iter()
        .map(|(_, key, label)| fkey_width(ui, key, label, compact))
        .chain(
            FNBAR_HINTS
                .iter()
                .map(|(key, label, _)| fkey_width(ui, key, label, compact)),
        )
        .sum();
    width + count.saturating_sub(1) as f32 * fkey_spacing(compact)
}

fn fkey_button(ui: &mut Ui, key: &str, label: &str, p: &Palette, compact: bool) -> egui::Response {
    let style = FkeyStyle::new(compact);
    let key_font = display_font(style.key_size);
    let label_font = body_font(style.label_size);
    let key_w = text_width(ui, key, &key_font) + style.key_pad;
    let label_w = text_width(ui, label, &label_font);
    let width = key_w + style.gap + label_w + style.pad * 2.0;
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, style.height), Sense::click());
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
        Pos2::new(rect.left() + style.pad + key_w / 2.0, rect.center().y),
        Vec2::new(key_w, style.badge_height),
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
        Pos2::new(badge_rect.right() + style.gap, rect.center().y),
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

fn column_geom(left: f32, right: f32, font_scale: f32) -> ColGeom {
    let width = right - left;
    let date_w = if width >= 430.0 * font_scale {
        DATE_W * font_scale
    } else {
        0.0
    };
    let size_w = if width >= 300.0 * font_scale {
        SIZE_W * font_scale
    } else {
        0.0
    };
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

fn file_mask_from_input(input: &str) -> Result<FileMask, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(FileMask::default());
    }
    let patterns = parse_patterns(trimmed);
    if patterns.is_empty() {
        return Err("パターンを入力してください（解除は空欄または *）".to_owned());
    }
    // AFX's conventional "all" masks clear the filter instead of creating a
    // literal filter that would still hide extensionless files.
    if patterns
        .iter()
        .any(|pattern| pattern == "*" || pattern == "*.*")
    {
        return Ok(FileMask::default());
    }
    Ok(FileMask {
        raw: trimmed.to_owned(),
        patterns,
    })
}

/// AFX-style "associated execution": Command+Enter on macOS, and the
/// physical Control+Enter key as well so Ctrl+Enter works everywhere.
fn consume_external_open_shortcut(ctx: &egui::Context) -> bool {
    ctx.input_mut(|i| {
        i.consume_key(Modifiers::COMMAND, Key::Enter) || i.consume_key(Modifiers::CTRL, Key::Enter)
    })
}

fn consume_text_event(ctx: &egui::Context, wanted: &str) -> bool {
    ctx.input_mut(|input| {
        if let Some(index) = input
            .events
            .iter()
            .position(|event| matches!(event, egui::Event::Text(text) if text == wanted))
        {
            input.events.remove(index);
            true
        } else {
            false
        }
    })
}

/// `.` toggles the thumbnail grid. Accept both the logical Period key and
/// text-only layouts, but never steal Shift+. (`>`) or modified shortcuts.
fn consume_thumbnail_shortcut(ctx: &egui::Context) -> bool {
    let by_key = ctx.input_mut(|input| {
        if let Some(index) = input.events.iter().position(|event| {
            matches!(
                event,
                egui::Event::Key {
                    key: Key::Period,
                    pressed: true,
                    modifiers,
                    ..
                } if *modifiers == Modifiers::NONE
            )
        }) {
            input.events.remove(index);
            true
        } else {
            false
        }
    });
    if by_key {
        consume_text_event(ctx, ".");
        return true;
    }
    consume_text_event(ctx, ".")
}

/// Colon is Shift+Semicolon on a US keyboard, but some layouts deliver a
/// logical `Key::Colon` or only the text event. Accept all of them and remove
/// an accompanying text event so the colon does not leak into the mask field.
fn consume_file_mask_shortcut(ctx: &egui::Context) -> bool {
    let by_key = ctx.input_mut(|i| {
        i.consume_key(Modifiers::SHIFT, Key::Semicolon)
            || i.consume_key(Modifiers::NONE, Key::Colon)
    });
    if by_key {
        consume_text_event(ctx, ":");
        return true;
    }
    consume_text_event(ctx, ":")
}

/// `?` is Shift+Slash on many layouts, but some layouts deliver a logical
/// `Key::Questionmark` or only the text event.
fn consume_help_shortcut(ctx: &egui::Context) -> bool {
    let by_key = ctx.input_mut(|i| {
        i.consume_key(Modifiers::SHIFT, Key::Slash)
            || i.consume_key(Modifiers::NONE, Key::Questionmark)
    });
    if by_key {
        consume_text_event(ctx, "?");
        return true;
    }
    consume_text_event(ctx, "?")
}

fn consume_search_shortcut(ctx: &egui::Context) -> bool {
    // `consume_key` ignores extra Shift/Alt modifiers; do not treat Shift+Slash
    // or Alt+Slash as the `/` shortcut.
    let modified = ctx.input_mut(|i| {
        i.consume_key(Modifiers::SHIFT, Key::Slash) || i.consume_key(Modifiers::ALT, Key::Slash)
    });
    if modified {
        return false;
    }
    let by_key = ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Slash));
    if by_key {
        consume_text_event(ctx, "/");
        return true;
    }
    consume_text_event(ctx, "/")
}

fn adjacent_image_index(rows: &[Entry], current_index: usize, delta: isize) -> Option<usize> {
    if delta == 0 {
        return None;
    }
    let mut index = (current_index as isize).saturating_add(delta);
    while index >= 0 && (index as usize) < rows.len() {
        let entry = &rows[index as usize];
        if !entry.is_parent() && !entry.is_dir_like() && fs::is_image_name(&entry.name) {
            return Some(index as usize);
        }
        index = index.saturating_add(delta);
    }
    None
}

fn pane_path_for_clipboard(pane: &Pane) -> String {
    archive::display_location(&pane.path)
}

fn current_file_path_for_clipboard(pane: &Pane) -> Option<String> {
    let entry = pane.current()?;
    (!entry.is_parent()).then(|| archive::display_location(&entry.path))
}

fn remote_transfer_direction(
    sources: &[PathBuf],
    dest: &Path,
) -> Result<Option<remote::Direction>, String> {
    if sources.is_empty() {
        return Ok(None);
    }
    let dest_remote = remote::is_remote(dest);
    let remote_sources = sources
        .iter()
        .filter(|source| remote::is_remote(source))
        .count();
    if dest_remote {
        if remote_sources > 0 {
            return Err("リモート同士のコピーには対応していません".to_owned());
        }
        Ok(Some(remote::Direction::Upload))
    } else if remote_sources > 0 {
        if remote_sources != sources.len() {
            return Err("ローカルとリモートの項目は同時にコピーできません".to_owned());
        }
        Ok(Some(remote::Direction::Download))
    } else {
        Ok(None)
    }
}

// ---------------------------------------------------------------------------
// Frame entry point
// ---------------------------------------------------------------------------

impl eframe::App for SpearmintApp {
    fn logic(&mut self, _ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // eframe skips `ui` while the window is minimized or occluded, but
        // still calls `logic` for repaint requests. Keep draining worker
        // events here so a finished track (or remote-audio download) starts
        // the next track even when the window is not visible.
        self.process_events();
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        theme::set_active_pixels_per_point(ctx.pixels_per_point());

        if ctx.input(|i| i.viewport().close_requested()) {
            let editor_dirty = matches!(
                &self.modal,
                Some(Modal::Editor { original, text, .. }) if original != text
            );
            if self.active_job.is_some()
                || self.archive_job.is_some()
                || self.command_job.is_some()
                || self.pending_delete
                || editor_dirty
            {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                if self.active_job.is_some() {
                    self.show_toast("転送中は終了できません。中止してから閉じてください", true);
                } else if self.archive_job.is_some() {
                    self.show_toast("圧縮中は終了できません。中止してから閉じてください", true);
                } else if self.command_job.is_some() {
                    self.show_toast(
                        "コマンド実行中は終了できません。中止してから閉じてください",
                        true,
                    );
                } else if self.pending_delete {
                    self.show_toast("削除処理が終わるまでお待ちください", true);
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
            } else {
                self.finish_viewer_video_before_exit();
                self.fade_audio_before_exit();
                self.save_settings();
            }
        }

        self.process_events();
        if self.pending_network_input.is_some() {
            // Poll from the UI thread while a network connection worker is
            // running. A cross-thread repaint request can be discarded by
            // eframe when the pass number advances, which would otherwise
            // leave the completed result waiting for unrelated input.
            ctx.request_repaint_after(Duration::from_millis(80));
        }
        self.process_due_refreshes(&ctx);
        self.handle_modal_keys(&ctx);
        self.handle_global_keys(&ctx);
        self.handle_dropped_files(&ctx);
        self.poll_viewer_video(&ctx);
        if self.viewer_fullscreen && !matches!(self.modal, Some(Modal::Viewer(_))) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
            self.viewer_fullscreen = false;
        }

        if let Some(toast) = &self.toast {
            let ttl = if toast.error { 5.5 } else { 3.2 };
            if toast.born.elapsed().as_secs_f32() >= ttl {
                self.toast = None;
            }
        }

        let p = self.palette;
        if matches!(self.modal, Some(Modal::Viewer(_)))
            || matches!(self.modal, Some(Modal::Help { .. }))
        {
            if matches!(self.modal, Some(Modal::Viewer(_))) {
                self.draw_fullscreen_viewer(ui, &p);
            } else {
                self.draw_fullscreen_help(ui, &p);
            }
            ctx.request_repaint_after(Duration::from_millis(1000));
            if ctx.input(|i| !i.events.is_empty()) {
                ctx.request_repaint();
            }
            return;
        }
        let filer_fullscreen = self.filer_fullscreen;
        let top_actions = if filer_fullscreen {
            Vec::new()
        } else {
            egui::Panel::top("spearmint-topbar")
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
                .inner
        };

        if self.filename_search.is_some() {
            egui::Panel::top("spearmint-findbar")
                .exact_size(FIND_BAR_H)
                .show_separator_line(false)
                .frame(
                    Frame::new()
                        .fill(p.panel_header)
                        .inner_margin(Margin {
                            left: 14,
                            right: 14,
                            top: 6,
                            bottom: 6,
                        })
                        .stroke(Stroke::new(1.0, p.line_dim)),
                )
                .show(ui, |ui| {
                    if let Some(search) = self.filename_search.as_ref() {
                        let count = self.pane(search.side).real_count();
                        draw_filename_search_bar(ui, &p, search, count);
                    }
                });
        }

        let fn_action = if !fnbar_visible(filer_fullscreen, self.show_key_hints) {
            None
        } else {
            egui::Panel::bottom("spearmint-fnbar")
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
                .inner
        };

        if self.audio_playback.is_some() {
            egui::Panel::bottom("spearmint-playback")
                .exact_size(PLAYBACK_BAR_H)
                .show_separator_line(false)
                .frame(
                    Frame::new()
                        .fill(p.panel_header)
                        .inner_margin(Margin {
                            left: 14,
                            right: 14,
                            top: 4,
                            bottom: 4,
                        })
                        .stroke(Stroke::new(1.0, p.line_dim)),
                )
                .show(ui, |ui| {
                    if let Some(playback) = self.audio_playback.as_ref() {
                        draw_playback_bar(ui, &p, playback, self.audio_loop_one);
                    }
                });
        }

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
        if let Some(action) = fn_action {
            match action {
                FnbarAction::Function(key) => self.perform_function(key),
                FnbarAction::History => self.open_history(),
                FnbarAction::Favorites => self.open_favorites(),
                FnbarAction::Places => self.open_places(),
                FnbarAction::Network => self.open_network(),
                FnbarAction::Settings => self.open_settings(),
            }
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

impl Drop for SpearmintApp {
    fn drop(&mut self) {
        self.webdav_mounts.clear();
        if let Some(dir) = self.remote_cache_dir.take() {
            let _ = std::fs::remove_dir_all(dir);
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
        if self.filename_search.is_some() {
            self.handle_filename_search_keys(ctx);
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

        // F keys are only assigned to actions without a normal-key equivalent.
        // The redundant F1/F2/F5-F8/F10 keys stay free for custom bindings.
        if consume_help_shortcut(ctx) {
            self.open_help();
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F3)) {
            self.copy_current_path();
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F4)) {
            self.copy_current_file_path();
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F9)) {
            self.open_pattern();
            return;
        }

        if ctx.input(|i| i.key_pressed(Key::Tab)) {
            ctx.input_mut(|i| {
                i.consume_key(Modifiers::NONE, Key::Tab);
                i.consume_key(Modifiers::SHIFT, Key::Tab);
            });
            self.switch_pane();
            return;
        }

        // AFX-style modifier arrows: Alt+Left/Right = history, Alt+Up/Down = page.
        if ctx.input_mut(|i| i.consume_key(Modifiers::ALT, Key::ArrowLeft)) {
            self.go_back(self.active);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::ALT, Key::ArrowRight)) {
            self.go_forward(self.active);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::ALT, Key::ArrowUp)) {
            self.pane_mut(self.active).move_page(-1.0);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::ALT, Key::ArrowDown)) {
            self.pane_mut(self.active).move_page(1.0);
            return;
        }
        if cfg!(windows) {
            if ctx.input_mut(|i| i.consume_key(Modifiers::CTRL, Key::ArrowLeft)) {
                self.cycle_windows_drive(false);
                return;
            }
            if ctx.input_mut(|i| i.consume_key(Modifiers::CTRL, Key::ArrowRight)) {
                self.cycle_windows_drive(true);
                return;
            }
        }

        // Enter variants (must be checked before plain Enter).
        if consume_external_open_shortcut(ctx) {
            self.open_external_current(self.active);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::SHIFT, Key::Enter)) {
            self.open_in_other_pane(self.active);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::SHIFT, Key::Backspace)) {
            self.exit_virtual(self.active);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::SHIFT, Key::Space)) {
            self.pane_mut(self.active).mark_current_and_move(-1);
            return;
        }

        // AFX-style single-key commands.
        if ctx.input_mut(|i| i.consume_key(Modifiers::SHIFT, Key::P)) {
            self.open_plugins();
            return;
        }
        if consume_file_mask_shortcut(ctx) {
            self.open_file_mask();
            return;
        }
        if consume_thumbnail_shortcut(ctx) {
            self.toggle_thumbnail_view();
            return;
        }
        if consume_search_shortcut(ctx) {
            self.open_filename_search();
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F)) {
            self.toggle_filer_fullscreen(ctx);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::SHIFT, Key::X)) {
            self.open_shell_here();
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::X)) {
            self.open_command_input();
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::SHIFT, Key::A)) {
            self.pane_mut(self.active).invert_marks(true);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::A)) {
            self.pane_mut(self.active).invert_marks(false);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::H)) {
            self.open_history();
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::J)) {
            self.open_favorites();
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::L)) {
            self.open_places();
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::N)) {
            self.open_network();
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Z)) {
            self.open_settings();
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::P)) {
            self.open_compress_modal();
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::SHIFT, Key::O)) {
            self.follow_active_pane();
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::O)) {
            self.follow_other_pane();
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::C)) {
            self.do_transfer(TransferOp::Copy);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::M)) {
            self.do_transfer(TransferOp::Move);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::R)) {
            self.start_rename();
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::S)) {
            self.open_sort();
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::SHIFT, Key::D)) {
            self.open_delete(true);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::D)) {
            self.open_delete(false);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::K)) {
            self.open_new_folder();
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::E)) {
            self.do_edit();
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::V)) {
            self.do_preview();
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Q)) {
            self.open_quit();
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Semicolon)) {
            self.toggle_current_favorite();
            return;
        }

        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            let side = self.active;
            if !self.pane(side).marked.is_empty() {
                self.pane_mut(side).clear_marks();
                return;
            }
            if !self.pane(side).name_filter.is_empty() {
                self.clear_active_name_filter();
                return;
            }
        }

        if self.thumbnail_view {
            // In the single-pane thumbnail grid, arrows move by cell/row.
            let columns = self.thumbnail_columns.max(1);
            if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowLeft)) {
                self.pane_mut(self.active).move_grid_horizontal(-1);
                return;
            }
            if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowRight)) {
                self.pane_mut(self.active).move_grid_horizontal(1);
                return;
            }
            if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowUp)) {
                self.pane_mut(self.active).move_grid_row(-1, columns);
                return;
            }
            if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowDown)) {
                self.pane_mut(self.active).move_grid_row(1, columns);
                return;
            }
        } else {
            // Left/right: move toward that pane; at the outer edge, go up.
            if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowLeft)) {
                self.horizontal_arrow(Side::Left);
                return;
            }
            if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowRight)) {
                self.horizontal_arrow(Side::Right);
                return;
            }
            if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowUp)) {
                self.pane_mut(self.active).move_cursor(-1);
                return;
            }
            if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowDown)) {
                self.pane_mut(self.active).move_cursor(1);
                return;
            }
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
            self.pane_mut(self.active).set_cursor(0);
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
            self.pane_mut(self.active).mark_current_and_move(1);
            return;
        }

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
            if let Some(Modal::Menu(menu)) = self.modal.as_mut() {
                if menu.kind == MenuKind::History && !menu.history_filter.is_empty() {
                    menu.history_filter.clear();
                    menu.apply_history_filter();
                    ctx.request_repaint();
                    return;
                }
            }
            if let Some(Modal::Viewer(viewer)) = self.modal.as_mut() {
                if viewer.search.open {
                    viewer.search.open = false;
                    viewer.search.focus = false;
                    if viewer.search.searching {
                        viewer.search.seq = viewer.search.seq.wrapping_add(1);
                        viewer.search.searching = false;
                        viewer.search.status = None;
                        viewer.search.error = false;
                    }
                    return;
                }
                if viewer.exif_open {
                    viewer.exif_open = false;
                    return;
                }
            }
            self.request_close_modal(ctx);
            return;
        }

        if self.handle_viewer_keys(ctx) {
            self.modal = None;
            return;
        }
        if self.handle_command_output_keys(ctx) {
            return;
        }
        self.handle_history_side_keys(ctx);
        if let Some(action) = self.handle_menu_keys(ctx) {
            self.perform_modal_action(action, ctx);
            return;
        }
        self.handle_help_keys(ctx);
        if let Some(action) = self.handle_sort_keys(ctx) {
            self.perform_modal_action(action, ctx);
            return;
        }

        let mut action: Option<ModalAction> = None;
        let has_audio = self.audio_playback.is_some();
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
                Modal::NetworkConnect { .. } => {
                    if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) {
                        action = Some(ModalAction::SubmitNetwork);
                    }
                }
                Modal::RemoteConnect { .. } => {
                    if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) {
                        action = Some(ModalAction::SubmitRemoteConnect);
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
                Modal::FileMask { .. } => {
                    if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) {
                        action = Some(ModalAction::SubmitFileMask);
                    }
                }
                Modal::ArchiveCreate { .. } => {
                    if ctx.input_mut(|i| {
                        i.consume_key(Modifiers::COMMAND, Key::Num1)
                            || i.consume_key(Modifiers::CTRL, Key::Num1)
                    }) {
                        action = Some(ModalAction::SetArchiveFormat(
                            archive::CompressionFormat::Zip,
                        ));
                    } else if ctx.input_mut(|i| {
                        i.consume_key(Modifiers::COMMAND, Key::Num2)
                            || i.consume_key(Modifiers::CTRL, Key::Num2)
                    }) {
                        action = Some(ModalAction::SetArchiveFormat(
                            archive::CompressionFormat::SevenZ,
                        ));
                    } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) {
                        action = Some(ModalAction::SubmitArchive);
                    }
                }
                Modal::ArchiveProgress { .. } => {}
                Modal::Alert { .. } => {
                    if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) {
                        action = Some(ModalAction::Close);
                    }
                }
                Modal::Help { .. } => {
                    if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) {
                        action = Some(ModalAction::Close);
                    }
                }
                Modal::Settings => {
                    if ctx.egui_wants_keyboard_input() {
                        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) {
                            action = Some(ModalAction::ApplyExternalEditorPath);
                        }
                    } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Num1)) {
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
                Modal::Conflict { .. } => {
                    if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::O)) {
                        action = Some(ModalAction::ConflictOverwrite);
                    } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::S)) {
                        action = Some(ModalAction::ConflictSkip);
                    }
                }
                Modal::CommandInput(_) => {
                    if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) {
                        action = Some(ModalAction::SubmitCommand);
                    } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Tab)) {
                        action = Some(ModalAction::ToggleCommandAppend);
                    }
                }
                Modal::CommandOutput(state) => {
                    if !state.running
                        && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter))
                    {
                        action = Some(ModalAction::Close);
                    }
                }
                Modal::Plugins => {
                    if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::R)) {
                        action = Some(ModalAction::ReloadPlugins);
                    } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::L)) {
                        action = Some(ModalAction::ToggleAudioLoop);
                    } else if has_audio
                        && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Space))
                    {
                        action = Some(ModalAction::ToggleAudioPause);
                    } else if has_audio && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::H))
                    {
                        action = Some(ModalAction::GotoPlayingTrack);
                    } else if has_audio && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::S))
                    {
                        action = Some(ModalAction::StopAudio);
                    } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) {
                        action = Some(ModalAction::Close);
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

    /// Returns true when the viewer should be closed.
    fn handle_viewer_keys(&mut self, ctx: &egui::Context) -> bool {
        if !viewer_shortcuts_apply(&self.modal) {
            return false;
        }
        let search_open = matches!(
            self.modal.as_ref(),
            Some(Modal::Viewer(viewer)) if viewer.search.open
        );
        if search_open {
            let previous = ctx.input_mut(|i| i.consume_key(Modifiers::SHIFT, Key::Enter));
            let next = if previous {
                false
            } else {
                ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter))
            };
            if previous || next {
                self.viewer_search_step(next, ctx);
            }
            return false;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F)) {
            let fullscreen = !ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(fullscreen));
            self.viewer_fullscreen = fullscreen;
            return false;
        }
        let searchable = matches!(
            self.modal.as_ref(),
            Some(Modal::Viewer(viewer)) if viewer_is_searchable(viewer)
        );
        if searchable && consume_search_shortcut(ctx) {
            if let Some(Modal::Viewer(viewer)) = self.modal.as_mut() {
                viewer.search.open = true;
                viewer.search.focus = true;
            }
            return false;
        }
        let markdown_view = matches!(
            self.modal.as_ref(),
            Some(Modal::Viewer(viewer)) if viewer.markdown_preview_available()
        );
        if markdown_view && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::P)) {
            if let Some(Modal::Viewer(viewer)) = self.modal.as_mut() {
                viewer.toggle_markdown_preview();
            }
            return false;
        }
        let mut pdf_page_consumed = false;
        let mut pdf_page_target = None;
        if let Some(Modal::Viewer(viewer)) = self.modal.as_ref() {
            if let ViewerContent::Pdf(pdf) = &viewer.content {
                let base = pdf
                    .pending
                    .map_or(pdf.page_index, |pending| pending.page_index);
                let page_fits = pdf.pending.is_none() && pdf_page_fits_view(viewer, pdf);
                let target = if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::PageUp)) {
                    pdf_page_consumed = true;
                    base.saturating_sub(1)
                } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::PageDown)) {
                    pdf_page_consumed = true;
                    (base + 1).min(pdf.page_count.saturating_sub(1))
                } else if page_fits
                    && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowUp))
                {
                    pdf_page_consumed = true;
                    base.saturating_sub(1)
                } else if page_fits
                    && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowDown))
                {
                    pdf_page_consumed = true;
                    (base + 1).min(pdf.page_count.saturating_sub(1))
                } else if ctx.input_mut(|i| {
                    i.consume_key(Modifiers::SHIFT, Key::G)
                        || i.consume_key(Modifiers::NONE, Key::End)
                }) {
                    pdf_page_consumed = true;
                    pdf.page_count.saturating_sub(1)
                } else if ctx.input_mut(|i| {
                    i.consume_key(Modifiers::NONE, Key::G)
                        || i.consume_key(Modifiers::NONE, Key::Home)
                }) {
                    pdf_page_consumed = true;
                    0
                } else {
                    base
                };
                if pdf_page_consumed && target != base {
                    pdf_page_target = Some(target);
                }
            }
        }
        if pdf_page_consumed {
            if let Some(target) = pdf_page_target {
                self.request_viewer_pdf_page(target);
            }
            return false;
        }
        let image_view = matches!(
            self.modal.as_ref(),
            Some(Modal::Viewer(viewer))
                if fs::is_image_name(&viewer.name)
                    || matches!(viewer.content, ViewerContent::Image(_))
        );
        if image_view {
            let step = if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowUp)) {
                Some(-1)
            } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowDown)) {
                Some(1)
            } else {
                None
            };
            if let Some(delta) = step {
                self.step_viewer_image(delta);
                return false;
            }
            if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::I)) {
                if let Some(Modal::Viewer(viewer)) = self.modal.as_mut() {
                    if matches!(viewer.content, ViewerContent::Image(_)) {
                        viewer.exif_open = !viewer.exif_open;
                    }
                }
                return false;
            }
        }
        let video_view = matches!(
            self.modal.as_ref(),
            Some(Modal::Viewer(viewer)) if matches!(viewer.content, ViewerContent::Video(_))
        );
        if video_view {
            if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Space)) {
                self.toggle_viewer_video_pause();
                return false;
            }
            let rotate_ccw = ctx.input_mut(|i| i.consume_key(Modifiers::SHIFT, Key::R));
            let rotate_cw = ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::R));
            if rotate_ccw {
                if let Some(Modal::Viewer(viewer)) = self.modal.as_mut() {
                    viewer.rotate_image(false);
                }
                return false;
            }
            if rotate_cw {
                if let Some(Modal::Viewer(viewer)) = self.modal.as_mut() {
                    viewer.rotate_image(true);
                }
                return false;
            }
            let seek_delta = if ctx.input_mut(|i| i.consume_key(Modifiers::SHIFT, Key::ArrowLeft)) {
                Some(-VIDEO_SEEK_LARGE_SECS)
            } else if ctx.input_mut(|i| i.consume_key(Modifiers::SHIFT, Key::ArrowRight)) {
                Some(VIDEO_SEEK_LARGE_SECS)
            } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowLeft)) {
                Some(-VIDEO_SEEK_SMALL_SECS)
            } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowRight)) {
                Some(VIDEO_SEEK_SMALL_SECS)
            } else {
                None
            };
            if let Some(delta) = seek_delta {
                if let Some(Modal::Viewer(viewer)) = self.modal.as_ref() {
                    if let ViewerContent::Video(video) = &viewer.content {
                        let target = video_seek_target(video.position, delta, video.info.duration);
                        self.seek_viewer_video(target);
                    }
                }
                return false;
            }
        }
        let Some(Modal::Viewer(viewer)) = self.modal.as_mut() else {
            return false;
        };
        if ctx.input_mut(|i| {
            i.consume_key(Modifiers::NONE, Key::Enter)
                || i.consume_key(Modifiers::NONE, Key::V)
                || i.consume_key(Modifiers::NONE, Key::Q)
        }) {
            return true;
        }
        let image = matches!(
            viewer.content,
            ViewerContent::Image(_) | ViewerContent::Pdf(_)
        );
        let line = 19.0;
        let column = 32.0;
        let page = (viewer.view_height * 0.8).max(120.0);
        let mut moved = false;

        if image {
            let rotate_ccw = ctx.input_mut(|i| i.consume_key(Modifiers::SHIFT, Key::R));
            let rotate_cw = ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::R));
            if rotate_ccw {
                viewer.rotate_image(false);
                return false;
            }
            if rotate_cw {
                viewer.rotate_image(true);
                return false;
            }
            let zoom_in = ctx.input_mut(|i| {
                i.consume_key(Modifiers::NONE, Key::Plus)
                    || i.consume_key(Modifiers::NONE, Key::Equals)
            });
            let zoom_out = ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Minus));
            let fit = ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::OpenBracket));
            let actual = ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::CloseBracket));
            if fit {
                viewer.set_fit();
                return false;
            }
            if actual {
                viewer.set_actual();
                return false;
            }
            if zoom_in {
                viewer.zoom_in();
                return false;
            }
            if zoom_out {
                viewer.zoom_out();
                return false;
            }
            if viewer.fit {
                return false;
            }
        }

        if matches!(viewer.content, ViewerContent::Video(_)) {
            return false;
        }

        if matches!(viewer.content, ViewerContent::Text(_))
            && !viewer.markdown_preview_active()
            && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::W))
        {
            viewer.wrap_text = !viewer.wrap_text;
            viewer.text_galley = None;
            viewer.text_job_width = None;
            viewer.text_line_starts.clear();
            viewer.scroll_x = 0.0;
            viewer.scroll_dirty = true;
            return false;
        }

        if matches!(viewer.content, ViewerContent::Binary(_)) {
            let lines = binary_visible_lines(viewer.view_height);
            let ViewerContent::Binary(binary) = &mut viewer.content else {
                return false;
            };
            let max_offset = binary_max_offset(binary.size, lines);
            let page_bytes = (lines as u64).saturating_mul(16);
            let target = if ctx.input_mut(|i| {
                i.consume_key(Modifiers::SHIFT, Key::G) || i.consume_key(Modifiers::NONE, Key::End)
            }) {
                Some(max_offset)
            } else if ctx.input_mut(|i| {
                i.consume_key(Modifiers::NONE, Key::G) || i.consume_key(Modifiers::NONE, Key::Home)
            }) {
                Some(0)
            } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::PageUp)) {
                Some(binary.offset.saturating_sub(page_bytes))
            } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::PageDown)) {
                Some(binary.offset.saturating_add(page_bytes).min(max_offset))
            } else if ctx.input_mut(|i| {
                i.consume_key(Modifiers::NONE, Key::ArrowUp)
                    || i.consume_key(Modifiers::NONE, Key::K)
            }) {
                Some(binary.offset.saturating_sub(16))
            } else if ctx.input_mut(|i| {
                i.consume_key(Modifiers::NONE, Key::ArrowDown)
                    || i.consume_key(Modifiers::NONE, Key::J)
            }) {
                Some(binary.offset.saturating_add(16).min(max_offset))
            } else {
                None
            };
            if let Some(offset) = target {
                binary.offset = offset;
                return false;
            }
            let wheel = ctx.input(|i| i.smooth_scroll_delta.y);
            if wheel != 0.0 {
                binary.wheel_accum += wheel;
                let steps = (binary.wheel_accum / VIEWER_BINARY_LINE_H).trunc();
                if steps != 0.0 {
                    binary.wheel_accum -= steps * VIEWER_BINARY_LINE_H;
                    let bytes = steps * 16.0;
                    binary.offset = if bytes > 0.0 {
                        binary.offset.saturating_sub(bytes as u64)
                    } else {
                        binary
                            .offset
                            .saturating_add((-bytes) as u64)
                            .min(max_offset)
                    };
                }
                ctx.request_repaint();
            }
            return false;
        }

        if ctx.input_mut(|i| i.consume_key(Modifiers::SHIFT, Key::G))
            || ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::End))
        {
            if viewer.scroll_y < viewer.max_scroll_y - 0.5 {
                viewer.scroll_to_bottom = true;
                moved = true;
            }
        } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::G))
            || ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Home))
        {
            viewer.scroll_to_bottom = false;
            moved = viewer.scroll_by(-1.0e9, -1.0e9);
        } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::PageUp)) {
            viewer.scroll_to_bottom = false;
            moved = viewer.scroll_by(0.0, -page);
        } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::PageDown)) {
            viewer.scroll_to_bottom = false;
            moved = viewer.scroll_by(0.0, page);
        } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowUp))
            || ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::K))
        {
            viewer.scroll_to_bottom = false;
            moved = viewer.scroll_by(0.0, -line);
        } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowDown))
            || ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::J))
        {
            viewer.scroll_to_bottom = false;
            moved = viewer.scroll_by(0.0, line);
        } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowLeft))
            || ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::H))
        {
            viewer.scroll_to_bottom = false;
            moved = viewer.scroll_by(-column, 0.0);
        } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowRight))
            || ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::L))
        {
            viewer.scroll_to_bottom = false;
            moved = viewer.scroll_by(column, 0.0);
        }
        if moved {
            viewer.scroll_dirty = true;
        }
        false
    }

    fn switch_history_side(&mut self, side: Side) {
        let entries = self.history_entries_for(side);
        if let Some(Modal::Menu(menu)) = self.modal.as_mut() {
            if menu.kind == MenuKind::History && menu.active_side != side {
                menu.active_side = side;
                menu.history_all = entries;
                menu.apply_history_filter();
                menu.side_scroll_accum = 0.0;
            }
        }
    }

    fn handle_history_side_keys(&mut self, ctx: &egui::Context) {
        let is_history = matches!(
            self.modal.as_ref(),
            Some(Modal::Menu(menu)) if menu.kind == MenuKind::History
        );
        if !is_history {
            return;
        }
        let mut target = if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowLeft)) {
            Some(Side::Left)
        } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowRight)) {
            Some(Side::Right)
        } else {
            None
        };
        if target.is_none() {
            let scroll = ctx.input(|input| input.smooth_scroll_delta);
            let horizontal = if scroll.x.abs() > scroll.y.abs() {
                scroll.x
            } else {
                0.0
            };
            let now = Instant::now();
            if let Some(Modal::Menu(menu)) = self.modal.as_mut() {
                if menu.side_scroll_lock_until.is_some_and(|until| now < until) {
                    menu.side_scroll_accum = 0.0;
                } else if horizontal.abs() > 0.01 {
                    if menu.side_scroll_accum * horizontal < 0.0 {
                        menu.side_scroll_accum = 0.0;
                    }
                    menu.side_scroll_accum += horizontal;
                    if menu.side_scroll_accum.abs() >= HISTORY_SIDE_SCROLL_STEP {
                        // Positive X means the content moved right, as when swiping
                        // right to reveal the preceding (left) history.
                        target = Some(if menu.side_scroll_accum > 0.0 {
                            Side::Left
                        } else {
                            Side::Right
                        });
                        menu.side_scroll_accum = 0.0;
                        menu.side_scroll_lock_until = Some(now + Duration::from_millis(450));
                    }
                }
            }
        }
        if let Some(side) = target {
            self.switch_history_side(side);
        }
    }

    fn handle_menu_keys(&mut self, ctx: &egui::Context) -> Option<ModalAction> {
        let Some(Modal::Menu(menu)) = self.modal.as_mut() else {
            return None;
        };
        if menu.kind == MenuKind::History {
            let typed: String = ctx.input(|input| {
                input
                    .events
                    .iter()
                    .filter_map(|event| match event {
                        egui::Event::Text(text) => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("")
            });
            let typed: String = typed
                .chars()
                .filter(|ch| ch.is_ascii_alphanumeric())
                .collect();
            let backspace = ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Backspace));
            let mut changed = false;
            if backspace && menu.history_filter.pop().is_some() {
                changed = true;
            }
            if !typed.is_empty() {
                for ch in typed.chars() {
                    if menu.history_filter.chars().count() >= 64 {
                        break;
                    }
                    menu.history_filter.push(ch);
                    changed = true;
                }
            }
            if changed {
                menu.apply_history_filter();
                ctx.request_repaint();
            }
        }
        let len = menu.entries.len();
        let mut jump = false;
        let mut toggle = false;
        if len > 0 && menu.kind == MenuKind::Favorites {
            if ctx.input_mut(|i| i.consume_key(Modifiers::SHIFT, Key::ArrowUp)) {
                return Some(ModalAction::MoveFavorite {
                    index: menu.selected,
                    delta: -1,
                });
            }
            if ctx.input_mut(|i| i.consume_key(Modifiers::SHIFT, Key::ArrowDown)) {
                return Some(ModalAction::MoveFavorite {
                    index: menu.selected,
                    delta: 1,
                });
            }
        }
        if len > 0 {
            if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowUp)) {
                menu.selected = if menu.selected == 0 {
                    len - 1
                } else {
                    menu.selected - 1
                };
                menu.scroll_selected = true;
            } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowDown)) {
                menu.selected = (menu.selected + 1) % len;
                menu.scroll_selected = true;
            } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::PageUp)) {
                menu.selected = menu.selected.saturating_sub(MENU_PAGE_ROWS);
                menu.scroll_selected = true;
            } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::PageDown)) {
                menu.selected = (menu.selected + MENU_PAGE_ROWS).min(len - 1);
                menu.scroll_selected = true;
            } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Home)) {
                menu.selected = 0;
                menu.scroll_selected = true;
            } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::End)) {
                menu.selected = len - 1;
                menu.scroll_selected = true;
            }
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter))
            && menu.entries.get(menu.selected).is_some()
        {
            jump = true;
        }
        if menu.kind == MenuKind::Favorites
            && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Space))
        {
            toggle = true;
        }
        if menu.kind != MenuKind::History {
            let numeric_keys = [
                (Key::Num0, 0usize),
                (Key::Num1, 1),
                (Key::Num2, 2),
                (Key::Num3, 3),
                (Key::Num4, 4),
                (Key::Num5, 5),
                (Key::Num6, 6),
                (Key::Num7, 7),
                (Key::Num8, 8),
                (Key::Num9, 9),
            ];
            for (key, index) in numeric_keys {
                if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, key)) {
                    if index < len {
                        menu.selected = index;
                        menu.scroll_selected = true;
                        jump = true;
                    }
                    break;
                }
            }
        }
        if cfg!(windows) && menu.kind == MenuKind::Places {
            for (key, letter) in WINDOWS_DRIVE_KEYS {
                if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, key)) {
                    if let Some(index) = windows_drive_menu_index(&menu.entries, letter) {
                        menu.selected = index;
                        menu.scroll_selected = true;
                        jump = true;
                    }
                    break;
                }
            }
        }
        if toggle {
            return Some(ModalAction::ToggleFavorite);
        }
        if jump {
            let entry = menu.entries.get(menu.selected)?;
            return Some(menu_target_action(&entry.target, menu.active_side));
        }
        None
    }

    fn handle_help_keys(&mut self, ctx: &egui::Context) {
        let Some(Modal::Help {
            scroll_y,
            scroll_dirty,
            scroll_to_bottom,
        }) = self.modal.as_mut()
        else {
            return;
        };
        let page = 300.0;
        let line = 20.0;
        let mut moved = false;
        if ctx.input_mut(|i| i.consume_key(Modifiers::SHIFT, Key::G))
            || ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::End))
        {
            *scroll_to_bottom = true;
        } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::G))
            || ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Home))
        {
            *scroll_y = 0.0;
            *scroll_to_bottom = false;
            moved = true;
        } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::PageUp)) {
            *scroll_y = (*scroll_y - page).max(0.0);
            *scroll_to_bottom = false;
            moved = true;
        } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::PageDown)) {
            *scroll_y += page;
            *scroll_to_bottom = false;
            moved = true;
        } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowUp)) {
            *scroll_y = (*scroll_y - line).max(0.0);
            *scroll_to_bottom = false;
            moved = true;
        } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowDown)) {
            *scroll_y += line;
            *scroll_to_bottom = false;
            moved = true;
        }
        if moved {
            *scroll_dirty = true;
        }
    }

    fn handle_sort_keys(&mut self, ctx: &egui::Context) -> Option<ModalAction> {
        let Some(Modal::Sort(sort)) = self.modal.as_mut() else {
            return None;
        };
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowUp)) {
            sort.move_selection(-1);
        } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowDown)) {
            sort.move_selection(1);
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowLeft)) {
            sort.set_direction(false);
        } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowRight)) {
            sort.set_direction(true);
        }
        let shortcut = if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F)) {
            Some(SortKey::Name)
        } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::S)) {
            Some(SortKey::Size)
        } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::T)) {
            Some(SortKey::Modified)
        } else {
            None
        };
        if let Some(key) = shortcut {
            sort.key = key;
            return Some(ModalAction::ApplySort {
                side: sort.side,
                sort: sort.spec(),
            });
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) {
            return Some(ModalAction::ApplySort {
                side: sort.side,
                sort: sort.spec(),
            });
        }
        None
    }

    fn open_current(&mut self, side: Side) {
        let Some(entry) = self.pane(side).current().cloned() else {
            return;
        };
        self.active = side;
        self.open_entry(side, &entry);
    }

    fn open_entry(&mut self, side: Side, entry: &Entry) {
        if entry.is_parent() {
            self.go_up(side);
        } else if entry.is_dir_like() {
            self.navigate(side, entry.path.clone(), None);
        } else if remote::is_remote(&entry.path) {
            if archive::format_for(Path::new(&entry.name)).is_some() {
                self.open_remote_archive(side, entry.path.clone(), entry.name.clone());
            } else if has_audio_plugin(&self.plugins, &entry.path, &entry.name) {
                self.start_audio_file(entry.path.clone(), entry.name.clone());
            } else {
                self.open_remote_viewer(entry.path.clone(), entry.name.clone());
            }
        } else if !archive::is_virtual(&entry.path) {
            if let Some(plugin) = self.plugins.find_for_path(&entry.path).cloned() {
                self.run_plugin(plugin, entry.path.clone(), entry.name.clone());
            } else if let Some(root) = archive::archive_root(&entry.path) {
                self.navigate(side, root, None);
            } else {
                self.open_viewer(entry.path.clone(), entry.name.clone());
            }
        } else {
            self.open_viewer(entry.path.clone(), entry.name.clone());
        }
    }

    fn open_external_current(&mut self, side: Side) {
        let Some(entry) = self.pane(side).current_real().cloned() else {
            return;
        };
        self.active = side;
        if archive::is_virtual(&entry.path) {
            self.show_toast("書庫内の項目は関連付けアプリで開けません", false);
            return;
        }
        if remote::is_remote(&entry.path) {
            self.show_toast("リモートの項目は関連付けアプリで開けません", false);
            return;
        }
        match fs::open_path(&entry.path) {
            Ok(()) => {}
            Err(err) => self.show_toast(err, true),
        }
    }

    fn open_in_other_pane(&mut self, side: Side) {
        let Some(entry) = self.pane(side).current_real().cloned() else {
            return;
        };
        if remote::is_remote(&entry.path) {
            self.active = side;
            if entry.is_parent() || entry.is_dir_like() {
                self.show_toast("リモートのフォルダは反対側のペインで開けません", false);
            } else if archive::format_for(Path::new(&entry.name)).is_some() {
                self.open_remote_archive(side.other(), entry.path, entry.name);
            } else {
                self.open_remote_viewer(entry.path, entry.name);
            }
            return;
        }
        let other = side.other();
        let target = if entry.is_parent() || entry.is_dir_like() {
            Some(entry.path.clone())
        } else if !archive::is_virtual(&entry.path) {
            archive::archive_root(&entry.path)
        } else {
            None
        };
        if let Some(target) = target {
            self.active = side;
            self.request_listing(other, target, LoadPurpose::Navigate { select: None });
        } else {
            self.open_viewer(entry.path, entry.name);
        }
    }

    fn perform_function(&mut self, key: FunctionKey) {
        match key {
            FunctionKey::Help => self.open_help(),
            FunctionKey::Rename => self.start_rename(),
            FunctionKey::CopyPath => self.copy_current_path(),
            FunctionKey::CopyFilePath => self.copy_current_file_path(),
            FunctionKey::Copy => self.do_transfer(TransferOp::Copy),
            FunctionKey::Move => self.do_transfer(TransferOp::Move),
            FunctionKey::NewFolder => self.open_new_folder(),
            FunctionKey::Delete => self.open_delete(false),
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
            ui.add_space(8.0);
            ui.label(
                RichText::new(format!("v{}", env!("CARGO_PKG_VERSION")))
                    .font(mono_font(11.0))
                    .color(p.text_dim),
            );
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
                    .on_hover_text("設定 (テーマ / 隠しファイル / スキャンライン / キーの説明)")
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
                if places
                    .on_hover_text("場所 / ボリュームへジャンプ (L)")
                    .clicked()
                {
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

    fn draw_fnbar(&self, ui: &mut Ui, p: &Palette) -> Option<FnbarAction> {
        let mut clicked = None;
        let compact = fnbar_width(ui, false) > ui.available_width();
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = fkey_spacing(compact);
            for (function, key, label) in FunctionKey::ALL {
                let response = fkey_button(ui, key, label, p, compact);
                let response = match function.tooltip() {
                    Some(tip) => response.on_hover_text(tip),
                    None => response,
                };
                if response.clicked() {
                    clicked = Some(FnbarAction::Function(function));
                }
            }
            for (key, label, action) in FNBAR_HINTS {
                if fkey_button(ui, key, label, p, compact).clicked() {
                    clicked = Some(action);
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
        let mut actions = Vec::new();
        let filer_scale = self.filer_font_size.scale();
        let playing_path = self
            .audio_playback
            .as_ref()
            .map(|playback| playback.source_path().to_path_buf());
        if self.thumbnail_view {
            let side = self.active;
            self.pane_rects = [Rect::NOTHING, Rect::NOTHING];
            self.pane_rects[side.index()] = rect;
            let drop_side = self.drop_target_side(ui.ctx());
            let drop_hover = drop_side == Some(side);
            let (pane_actions, requests, columns) = {
                let mut state = ThumbnailDrawState {
                    cache: &self.thumbnail_cache,
                    requests: Vec::new(),
                    columns: self.thumbnail_columns.max(1),
                };
                let pane_actions = match side {
                    Side::Left => draw_pane(
                        ui,
                        rect,
                        &mut self.left,
                        Side::Left,
                        true,
                        p,
                        filer_scale,
                        drop_hover,
                        playing_path.as_deref(),
                        Some(&mut state),
                    ),
                    Side::Right => draw_pane(
                        ui,
                        rect,
                        &mut self.right,
                        Side::Right,
                        true,
                        p,
                        filer_scale,
                        drop_hover,
                        playing_path.as_deref(),
                        Some(&mut state),
                    ),
                };
                (pane_actions, state.requests, state.columns)
            };
            self.thumbnail_columns = columns.max(1);
            for path in requests {
                self.ensure_thumbnail(path);
            }
            actions = pane_actions;
        } else {
            let left_w = ((rect.width() - PANE_GAP) / 2.0).floor();
            let left_rect = Rect::from_min_size(rect.min, Vec2::new(left_w, rect.height()));
            let right_rect = Rect::from_min_size(
                Pos2::new(rect.min.x + left_w + PANE_GAP, rect.min.y),
                Vec2::new(rect.width() - left_w - PANE_GAP, rect.height()),
            );
            self.pane_rects = [left_rect, right_rect];

            let drop_side = self.drop_target_side(ui.ctx());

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
                filer_scale,
                drop_side == Some(Side::Left),
                playing_path.as_deref(),
                None,
            ));
            actions.extend(draw_pane(
                ui,
                right_rect,
                &mut self.right,
                Side::Right,
                self.active == Side::Right,
                p,
                filer_scale,
                drop_side == Some(Side::Right),
                playing_path.as_deref(),
                None,
            ));
        }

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
            let side = self.pane_under_pointer(ctx).unwrap_or(self.active);
            if archive::is_virtual(&self.pane(side).path) {
                None
            } else {
                Some(side)
            }
        } else {
            None
        }
    }

    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        if self.modal.is_some() || self.active_job.is_some() || self.pending_delete {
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
        if archive::is_virtual(&dest) {
            self.show_toast("書庫内へはコピーできません", false);
            return;
        }
        if dropped.iter().any(|path| archive::is_virtual(path)) {
            return;
        }
        self.begin_transfer_flow(TransferOp::Copy, dropped, dest, None);
    }
}

fn low_dpi_text(ui: &Ui) -> bool {
    ui.ctx().pixels_per_point() < 1.5
}

fn format_playback_elapsed(duration: Duration) -> String {
    let seconds = duration.as_secs();
    if seconds >= 3600 {
        format!(
            "{}:{:02}:{:02}",
            seconds / 3600,
            (seconds % 3600) / 60,
            seconds % 60
        )
    } else {
        format!("{:02}:{:02}", seconds / 60, seconds % 60)
    }
}

fn build_audio_queue(
    plugins: &plugin::PluginStore,
    rows: &[Entry],
    path: &Path,
) -> (Vec<PathBuf>, usize) {
    let queue: Vec<PathBuf> = rows
        .iter()
        .filter(|entry| !entry.is_parent() && !entry.is_dir_like())
        .filter(|entry| has_audio_plugin(plugins, &entry.path, &entry.name))
        .map(|entry| entry.path.clone())
        .collect();
    match queue.iter().position(|candidate| candidate == path) {
        Some(index) => (queue, index),
        None => (vec![path.to_path_buf()], 0),
    }
}

fn has_audio_plugin(plugins: &plugin::PluginStore, path: &Path, name: &str) -> bool {
    // Remote locations are base64-encoded virtual paths, so their extension
    // must be read from the file name rather than from `path`.
    let probe = if remote::is_remote(path) {
        Path::new(name)
    } else {
        path
    };
    matches!(
        plugins.find_for_path(probe),
        Some(plugin) if matches!(&plugin.action, PluginAction::Audio)
    )
}

fn audio_queue_entry_exists(path: &Path) -> bool {
    remote::is_remote(path) || path.is_file()
}

fn audio_source_name(path: &Path) -> String {
    if remote::is_remote(path) {
        remote::remote_file_name(path)
    } else {
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned())
    }
    .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

fn audio_display_title(title: &str, artist: &str) -> String {
    let artist = artist.trim();
    if artist.is_empty() {
        title.to_owned()
    } else {
        format!("{artist} - {title}")
    }
}

fn format_playback_position(elapsed: Duration, duration: Option<Duration>) -> String {
    let elapsed_text = format_playback_elapsed(elapsed);
    let Some(total) = duration.filter(|duration| !duration.is_zero()) else {
        return elapsed_text;
    };
    let percent = (elapsed.as_secs_f64() / total.as_secs_f64() * 100.0)
        .clamp(0.0, 100.0)
        .round() as u32;
    format!(
        "{elapsed_text} / {} ({percent:>2}%)",
        format_playback_elapsed(total)
    )
}

fn audio_playback_position(
    base: Duration,
    segment_elapsed: Duration,
    paused_at: Option<Duration>,
) -> Duration {
    paused_at.unwrap_or_else(|| base.saturating_add(segment_elapsed))
}

fn clamp_video_position(position: Duration, duration: Option<Duration>) -> Duration {
    duration
        .map(|duration| position.min(duration))
        .unwrap_or(position)
}

fn video_status_label(
    position: Duration,
    duration: Option<Duration>,
    paused: bool,
    finished: bool,
    scrub: Option<Duration>,
) -> String {
    let label = if scrub.is_some() {
        "シーク"
    } else if finished {
        "再生終了"
    } else if paused {
        "一時停止中"
    } else {
        "再生中"
    };
    let shown = if finished {
        duration.unwrap_or(position)
    } else {
        clamp_video_position(scrub.unwrap_or(position), duration)
    };
    format!("{label} {}", format_playback_position(shown, duration))
}

fn video_progress_fraction(position: Duration, duration: Option<Duration>) -> f32 {
    let Some(duration) = duration.filter(|duration| !duration.is_zero()) else {
        return 0.0;
    };
    (position.as_secs_f64() / duration.as_secs_f64()).clamp(0.0, 1.0) as f32
}

fn video_seek_target(position: Duration, delta_secs: i64, duration: Option<Duration>) -> Duration {
    let seconds = (position.as_secs_f64() + delta_secs as f64).max(0.0);
    let target = Duration::from_secs_f64(seconds);
    duration
        .map(|duration| target.min(duration))
        .unwrap_or(target)
}

fn video_scrub_position(x: f32, track: Rect, duration: Duration) -> Duration {
    let fraction = if track.width() > 0.0 {
        ((x - track.left()) / track.width()).clamp(0.0, 1.0)
    } else {
        0.0
    };
    Duration::from_secs_f64(duration.as_secs_f64() * f64::from(fraction))
}

fn draw_loop_indicator(painter: &egui::Painter, center: Pos2, color: Color32) {
    let radius = 4.2_f32;
    let start = -0.55_f32;
    let sweep = 5.45_f32;
    let steps = 24;
    let stroke = Stroke::new(1.5, color);
    let mut points = Vec::with_capacity(steps + 1);
    for step in 0..=steps {
        let angle = start + sweep * step as f32 / steps as f32;
        points.push(center + Vec2::new(angle.cos(), angle.sin()) * radius);
    }
    painter.add(egui::Shape::line(points, stroke));
    let end_angle = start + sweep;
    let end = center + Vec2::new(end_angle.cos(), end_angle.sin()) * radius;
    let tangent = Vec2::new(-end_angle.sin(), end_angle.cos());
    let normal = Vec2::new(tangent.y, -tangent.x);
    let arrow_len = 3.2_f32;
    let arrow_half = 1.8_f32;
    let base = end - tangent * arrow_len;
    painter.line_segment([end, base + normal * arrow_half], stroke);
    painter.line_segment([end, base - normal * arrow_half], stroke);
}

fn draw_filename_search_bar(ui: &mut Ui, p: &Palette, search: &FilenameSearch, count: usize) {
    let width = ui.available_width();
    let height = ui.available_height().max(16.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let painter = ui.painter().with_clip_rect(rect);
    let prefix_font = body_font(11.5);
    let suffix_font = body_font(11.0);
    let query_font = body_font(12.0);
    let prefix = format!("/ ファイル名検索（{}）", search.side.pane_label());
    let suffix = format!("一致 {count} ・ ↑↓: 移動 ・ Enter: 確定 ・ Esc: キャンセル");
    let prefix_w = text_width(ui, &prefix, &prefix_font);
    let suffix_w = text_width(ui, &suffix, &suffix_font);
    painter.text(
        Pos2::new(rect.left(), rect.center().y),
        Align2::LEFT_CENTER,
        prefix,
        prefix_font,
        p.accent,
    );
    painter.text(
        Pos2::new(rect.right(), rect.center().y),
        Align2::RIGHT_CENTER,
        suffix,
        suffix_font,
        p.text_muted,
    );
    let field_left = rect.left() + prefix_w + 12.0;
    let field_right = (rect.right() - suffix_w - 12.0)
        .max(field_left + 60.0)
        .min(rect.right());
    let field_width = (field_right - field_left).max(40.0);
    let field_rect = Rect::from_min_size(
        Pos2::new(field_left, rect.center().y - 10.0),
        Vec2::new(field_width, 20.0),
    );
    painter.rect_filled(field_rect, 2.0, p.bg_deep);
    painter.rect_stroke(
        field_rect,
        2.0,
        Stroke::new(1.0, p.accent),
        StrokeKind::Inside,
    );
    let text_left = field_rect.left() + 8.0;
    let text_right = field_rect.right() - 8.0;
    let inner_w = (text_right - text_left).max(0.0);
    if search.query.is_empty() {
        let placeholder = elide_middle(
            ui,
            "ファイル名を含む文字（大文字・小文字は区別しません）",
            &query_font,
            inner_w,
        )
        .0;
        painter.text(
            Pos2::new(text_left, field_rect.center().y),
            Align2::LEFT_CENTER,
            placeholder,
            query_font,
            p.text_dim,
        );
    } else {
        let shown = elide_start(ui, &search.query, &query_font, (inner_w - 8.0).max(0.0));
        let shown_w = text_width(ui, &shown, &query_font);
        painter.text(
            Pos2::new(text_left, field_rect.center().y),
            Align2::LEFT_CENTER,
            shown,
            query_font,
            p.text,
        );
        let caret_x = (text_left + shown_w + 2.0).min(text_right);
        painter.line_segment(
            [
                Pos2::new(caret_x, field_rect.center().y - 5.5),
                Pos2::new(caret_x, field_rect.center().y + 5.5),
            ],
            Stroke::new(1.0, p.accent),
        );
    }
}

fn draw_playback_bar(ui: &mut Ui, p: &Palette, playback: &AudioPlayback, loop_one: bool) {
    let width = ui.available_width();
    let height = ui.available_height().max(16.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let painter = ui.painter().with_clip_rect(rect);
    let paused = playback.is_paused();
    let prefix = if paused {
        "♪ 一時停止中"
    } else {
        "♪ 再生中"
    };
    let prefix_font = body_font(11.5);
    let title_font = body_font(12.0);
    let suffix_font = body_font(11.0);
    let position = format_playback_position(playback.position(), playback.duration);
    let suffix = format!("{position} ・ {} ・ 停止: Shift+P", playback.player);
    let prefix_w = text_width(ui, prefix, &prefix_font);
    let suffix_w = text_width(ui, &suffix, &suffix_font);
    let title_offset = if loop_one {
        prefix_w + 8.0 + 11.0 + 9.0
    } else {
        prefix_w + 12.0
    };
    let title_max = (rect.width() - title_offset - suffix_w - 16.0).max(0.0);
    let display_title = audio_display_title(&playback.title, &playback.artist);
    let title = if title_max > 0.0 {
        elide_middle(ui, &display_title, &title_font, title_max).0
    } else {
        String::new()
    };
    painter.text(
        Pos2::new(rect.left(), rect.center().y),
        Align2::LEFT_CENTER,
        prefix,
        prefix_font,
        if paused { p.mark } else { p.accent },
    );
    if loop_one {
        draw_loop_indicator(
            &painter,
            Pos2::new(rect.left() + prefix_w + 8.0 + 5.5, rect.center().y),
            if paused { p.mark } else { p.accent },
        );
    }
    if !title.is_empty() {
        painter.text(
            Pos2::new(rect.left() + title_offset, rect.center().y),
            Align2::LEFT_CENTER,
            title,
            title_font,
            p.text,
        );
    }
    painter.text(
        Pos2::new(rect.right(), rect.center().y),
        Align2::RIGHT_CENTER,
        suffix,
        suffix_font,
        p.text_muted,
    );
}

fn is_playing_entry(entry: &Entry, playing_path: Option<&Path>) -> bool {
    !entry.is_parent() && playing_path.is_some_and(|path| entry.path.as_path() == path)
}

#[allow(clippy::too_many_arguments)]
fn draw_pane(
    ui: &mut Ui,
    rect: Rect,
    pane: &mut Pane,
    side: Side,
    active: bool,
    p: &Palette,
    filer_scale: f32,
    drop_hover: bool,
    playing_path: Option<&Path>,
    thumbnail: Option<&mut ThumbnailDrawState<'_>>,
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
    let path_text = archive::display_location(&pane.path);
    let path_font = body_font((if low_dpi_text(ui) { 13.0 } else { 12.0 }) * filer_scale);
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

    let col_h = COL_H * filer_scale;
    let list_top = if thumbnail.is_some() {
        header.bottom()
    } else {
        header.bottom() + col_h
    };
    if thumbnail.is_none() {
        // Column header.
        let col_rect = Rect::from_min_size(
            Pos2::new(inner.left(), header.bottom()),
            Vec2::new(inner.width(), col_h),
        );
        painter.rect_filled(col_rect, 0.0, p.panel_column);
        painter.line_segment(
            [col_rect.left_bottom(), col_rect.right_bottom()],
            Stroke::new(1.0, p.line_dim),
        );
        let col_font = body_font((if low_dpi_text(ui) { 12.0 } else { 11.0 }) * filer_scale);
        let cols = column_geom(col_rect.left(), col_rect.right(), filer_scale);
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
    }

    // Footer with item count, marks, and free space.
    let footer_h = FOOTER_H * filer_scale;
    let footer = Rect::from_min_size(
        Pos2::new(inner.left(), inner.bottom() - footer_h),
        Vec2::new(inner.width(), footer_h),
    );
    painter.rect_filled(footer, 0.0, p.panel_footer);
    painter.line_segment(
        [footer.left_top(), footer.right_top()],
        Stroke::new(1.0, p.line_dim),
    );
    let footer_font = body_font((if low_dpi_text(ui) { 12.0 } else { 11.0 }) * filer_scale);
    let footer_y = footer.center().y;
    let mut left_text = if pane.loaded {
        let (position, total) = pane.cursor_position();
        format!("{position}/{total} 項目")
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
    let mut content_right = footer.left() + 10.0 + left_width;
    if marked > 0 {
        let mark_text = format!(
            "  /  {marked} マーク ・ 合計 {}",
            format_size(pane.marked_size())
        );
        painter.text(
            Pos2::new(content_right, footer_y),
            Align2::LEFT_CENTER,
            &mark_text,
            footer_font.clone(),
            p.mark,
        );
        content_right += text_width(ui, &mark_text, &footer_font);
    }
    let right_info: Option<(String, Color32)> = if let Some(disk) = &pane.disk {
        Some((format!("空き {}", format_size(disk.free)), p.text_muted))
    } else if remote::is_remote(&pane.path) {
        Some(("SSH / SCP ・ 読み取り専用".to_owned(), p.info))
    } else if archive::is_virtual(&pane.path) {
        Some(("書庫内 ・ 読み取り専用".to_owned(), p.info))
    } else {
        None
    };
    let right_reserve = right_info
        .as_ref()
        .map(|(text, _)| text_width(ui, text, &footer_font) + 16.0)
        .unwrap_or(0.0);
    let mut filter_labels = Vec::new();
    if !pane.name_filter.is_empty() {
        filter_labels.push(format!("検索: {}", pane.name_filter));
    }
    if !pane.mask.is_all() {
        filter_labels.push(format!("マスク: {}", pane.mask.raw));
    }
    if !filter_labels.is_empty() {
        let filter_text = format!("  /  {}", filter_labels.join("  /  "));
        let available = footer.right() - 10.0 - right_reserve - content_right;
        if available > 12.0 {
            let shown = elide_middle(ui, &filter_text, &footer_font, available).0;
            painter.text(
                Pos2::new(content_right, footer_y),
                Align2::LEFT_CENTER,
                shown,
                footer_font.clone(),
                p.info,
            );
        }
    }
    if let Some((text, color)) = right_info {
        painter.text(
            Pos2::new(footer.right() - 10.0, footer_y),
            Align2::RIGHT_CENTER,
            text,
            footer_font,
            color,
        );
    }

    // The list viewport between the column header and the footer.
    let list_rect = Rect::from_min_max(
        Pos2::new(inner.left(), list_top),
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
        let empty_message = if !pane.name_filter.is_empty() {
            "検索に一致する項目がありません"
        } else if !pane.mask.is_all() {
            "マスクに一致する項目がありません"
        } else {
            "このフォルダは空です"
        };
        overlay.label(
            RichText::new(empty_message)
                .font(body_font(13.0))
                .color(p.text_muted),
        );
    } else if let Some(thumbnail) = thumbnail {
        draw_thumbnail_grid(
            ui,
            list_rect,
            pane,
            side,
            active,
            p,
            filer_scale,
            thumbnail,
            playing_path,
            &mut actions,
        );
        if pane.loading {
            ui.ctx().request_repaint_after(Duration::from_millis(120));
        }
    } else {
        let mut list_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(list_rect)
                .layout(Layout::top_down(Align::Min)),
        );
        list_ui.set_clip_rect(list_rect);
        list_ui.spacing_mut().item_spacing = Vec2::new(0.0, 0.0);
        let view_h = list_rect.height().max(1.0);
        let row_h = filer_row_height(filer_scale);
        pane.last_list_height = view_h;
        pane.last_visible_rows = ((view_h / row_h).floor() as usize).max(1);
        let row_count = pane.rows.len();
        let max_offset = (row_count as f32 * row_h - view_h).max(0.0);
        let mut scroll = ScrollArea::vertical()
            .id_salt(("pane-scroll", side.index()))
            .auto_shrink([false, false])
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded);
        if pane.scroll_to_cursor {
            let row_top = pane.cursor as f32 * row_h;
            let current = pane.scroll_offset.clamp(0.0, max_offset);
            let target = if row_top < current {
                row_top
            } else if row_top + row_h > current + view_h {
                row_top + row_h - view_h
            } else {
                current
            };
            scroll = scroll.vertical_scroll_offset(target.clamp(0.0, max_offset));
        }
        let output = scroll.show_rows(&mut list_ui, row_h, row_count, |ui, range| {
            for index in range {
                let entry = pane.rows[index].clone();
                draw_row(
                    ui,
                    &entry,
                    index,
                    pane,
                    side,
                    active,
                    p,
                    filer_scale,
                    is_playing_entry(&entry, playing_path),
                    &mut actions,
                );
            }
        });
        pane.scroll_offset = output.state.clamped_offset().y;
        pane.scroll_to_cursor = false;
        if pane.loading {
            ui.ctx().request_repaint_after(Duration::from_millis(120));
        }
    }

    if pane.loaded && !pane.rows.iter().any(|entry| !entry.is_parent()) {
        let message = if !pane.name_filter.is_empty() {
            "検索に一致する項目がありません（Esc で解除）"
        } else if !pane.mask.is_all() {
            "マスクに一致する項目がありません（: で変更）"
        } else {
            ""
        };
        if !message.is_empty() {
            painter.text(
                list_rect.center(),
                Align2::CENTER_CENTER,
                message,
                body_font(13.0),
                p.text_muted,
            );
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

fn thumbnail_columns_for_width(width: f32) -> usize {
    let usable = (width - THUMB_GRID_PAD * 2.0 - THUMB_SCROLLBAR_SPACE).max(THUMB_GRID_MIN_W);
    (((usable + THUMB_GRID_GAP) / (THUMB_GRID_MIN_W + THUMB_GRID_GAP)).floor() as usize).max(1)
}

fn thumbnail_cell_width(width: f32, columns: usize) -> f32 {
    let usable = (width - THUMB_GRID_PAD * 2.0 - THUMB_SCROLLBAR_SPACE).max(THUMB_GRID_MIN_W);
    let columns = columns.max(1) as f32;
    ((usable - THUMB_GRID_GAP * (columns - 1.0)) / columns).max(1.0)
}

fn filer_row_height(font_scale: f32) -> f32 {
    ROW_H * font_scale
}

fn thumbnail_cell_height(font_scale: f32) -> f32 {
    THUMB_CELL_H + (font_scale - 1.0) * 45.0
}

#[allow(clippy::too_many_arguments)]
fn draw_thumbnail_grid(
    ui: &mut Ui,
    list_rect: Rect,
    pane: &mut Pane,
    side: Side,
    active: bool,
    p: &Palette,
    filer_scale: f32,
    thumbnail: &mut ThumbnailDrawState<'_>,
    playing_path: Option<&Path>,
    actions: &mut Vec<PaneAction>,
) {
    let columns = thumbnail_columns_for_width(list_rect.width());
    thumbnail.columns = columns;
    let card_w = thumbnail_cell_width(list_rect.width(), columns);
    let cell_h = thumbnail_cell_height(filer_scale);
    let view_h = list_rect.height().max(1.0);
    pane.last_list_height = view_h;
    let rows_per_page = (((view_h - THUMB_GRID_PAD * 2.0 + THUMB_GRID_GAP)
        / (cell_h + THUMB_GRID_GAP))
        .floor() as usize)
        .max(1);
    pane.last_visible_rows = rows_per_page.saturating_mul(columns).max(1);
    let row_count = pane.rows.len().div_ceil(columns);
    let stride = cell_h + THUMB_GRID_GAP;
    let total_h = THUMB_GRID_PAD * 2.0
        + row_count as f32 * cell_h
        + row_count.saturating_sub(1) as f32 * THUMB_GRID_GAP;
    let max_offset = (total_h - view_h).max(0.0);

    let mut grid_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(list_rect)
            .layout(Layout::top_down(Align::Min)),
    );
    grid_ui.set_clip_rect(list_rect);
    grid_ui.spacing_mut().item_spacing = Vec2::new(0.0, 0.0);
    let mut scroll = ScrollArea::vertical()
        .id_salt(("pane-thumbnail-scroll", side.index()))
        .auto_shrink([false, false])
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded);
    if pane.scroll_to_cursor {
        let row = pane.cursor / columns;
        let row_top = THUMB_GRID_PAD + row as f32 * stride;
        let current = pane.scroll_offset.clamp(0.0, max_offset);
        let target = if row_top < current {
            row_top
        } else if row_top + cell_h > current + view_h {
            row_top + cell_h - view_h
        } else {
            current
        };
        scroll = scroll.vertical_scroll_offset(target.clamp(0.0, max_offset));
    }
    let output = scroll.show_viewport(&mut grid_ui, |ui, viewport| {
        ui.set_height(total_h);
        let origin = ui.max_rect().min;
        if row_count == 0 {
            return;
        }
        let first_row = (((viewport.min.y - THUMB_GRID_PAD) / stride)
            .floor()
            .max(0.0) as usize)
            .min(row_count);
        let last_row = ((((viewport.max.y - THUMB_GRID_PAD) / stride)
            .floor()
            .max(-1.0) as usize)
            + 1)
        .min(row_count);
        for row in first_row..last_row {
            let y = origin.y + THUMB_GRID_PAD + row as f32 * stride;
            for column in 0..columns {
                let index = row * columns + column;
                let Some(entry) = pane.rows.get(index).cloned() else {
                    break;
                };
                let x = origin.x + THUMB_GRID_PAD + column as f32 * (card_w + THUMB_GRID_GAP);
                let card_rect = Rect::from_min_size(Pos2::new(x, y), Vec2::new(card_w, cell_h));
                draw_thumbnail_card(
                    ui,
                    card_rect,
                    &entry,
                    index,
                    pane,
                    side,
                    active,
                    p,
                    filer_scale,
                    is_playing_entry(&entry, playing_path),
                    thumbnail,
                    actions,
                );
            }
        }
    });
    pane.scroll_offset = output.state.clamped_offset().y;
    pane.scroll_to_cursor = false;
}

#[allow(clippy::too_many_arguments)]
fn draw_thumbnail_card(
    ui: &mut Ui,
    card_rect: Rect,
    entry: &Entry,
    index: usize,
    pane: &mut Pane,
    side: Side,
    active: bool,
    p: &Palette,
    filer_scale: f32,
    is_playing: bool,
    thumbnail: &mut ThumbnailDrawState<'_>,
    actions: &mut Vec<PaneAction>,
) {
    let response = ui.interact(
        card_rect,
        Id::unique(("thumb-card", side.index(), index)),
        Sense::click(),
    );
    let is_cursor = pane.cursor == index;
    let is_marked = !entry.is_parent() && pane.marked.contains(&entry.path);
    let hovered = response.hovered();
    let selected = is_cursor && active;
    let bg = if selected {
        p.accent_deep
    } else if hovered {
        p.row_hover
    } else if is_marked {
        p.row_marked
    } else {
        p.panel_header
    };
    let border = if selected {
        p.accent
    } else if is_marked {
        p.mark
    } else if hovered {
        p.line_bright
    } else {
        p.line_dim
    };
    let painter = ui.painter().with_clip_rect(card_rect);
    painter.rect_filled(card_rect, 0.0, bg);
    painter.rect_stroke(
        card_rect,
        0.0,
        Stroke::new(if selected { 2.0 } else { 1.0 }, border),
        StrokeKind::Inside,
    );

    let preview_rect = Rect::from_min_size(
        Pos2::new(card_rect.left() + 8.0, card_rect.top() + 8.0),
        Vec2::new((card_rect.width() - 16.0).max(1.0), THUMB_PREVIEW_H),
    );
    painter.rect_filled(preview_rect, 0.0, p.bg_deep);
    painter.rect_stroke(
        preview_rect,
        0.0,
        Stroke::new(1.0, p.line_dim),
        StrokeKind::Inside,
    );
    let is_image = !entry.is_parent() && !entry.is_dir_like() && fs::is_image_name(&entry.name);
    if is_image {
        thumbnail.requests.push(entry.path.clone());
        match thumbnail.cache.get(&entry.path).map(|entry| &entry.state) {
            Some(ThumbnailState::Ready {
                texture,
                width,
                height,
            }) => {
                let aspect = *width as f32 / (*height).max(1) as f32;
                let area = preview_rect.shrink(4.0);
                let (fit_w, fit_h) = if area.width() / area.height() > aspect {
                    (area.height() * aspect, area.height())
                } else {
                    (area.width(), area.width() / aspect.max(0.001))
                };
                let image_rect = Rect::from_center_size(
                    area.center(),
                    Vec2::new(fit_w.max(1.0), fit_h.max(1.0)),
                );
                painter.image(
                    texture.id(),
                    image_rect,
                    Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                    Color32::WHITE,
                );
            }
            Some(ThumbnailState::Failed) => {
                painter.text(
                    preview_rect.center(),
                    Align2::CENTER_CENTER,
                    "読込失敗",
                    body_font(11.0 * filer_scale),
                    p.danger,
                );
            }
            None => {
                painter.text(
                    preview_rect.center(),
                    Align2::CENTER_CENTER,
                    "読込中…",
                    body_font(11.0 * filer_scale),
                    p.text_muted,
                );
            }
        }
    } else {
        let icon_rect = Rect::from_center_size(preview_rect.center(), Vec2::new(48.0, 48.0));
        sprites::draw_entry_icon(
            &painter,
            icon_rect,
            &entry.name,
            entry.kind,
            entry.is_parent(),
            false,
            p.bg_deep,
            p,
        );
    }
    if is_marked {
        let mark_rect = Rect::from_center_size(
            Pos2::new(preview_rect.left() + 9.0, preview_rect.top() + 9.0),
            Vec2::new(8.0, 8.0),
        );
        painter.rect_filled(mark_rect, 0.0, p.mark);
        painter.rect_stroke(
            mark_rect,
            0.0,
            Stroke::new(1.0, p.bg_deep),
            StrokeKind::Inside,
        );
    }

    let name_font = body_font((if low_dpi_text(ui) { 14.0 } else { 12.5 }) * filer_scale);
    let raw_name = if entry.is_parent() {
        "..".to_owned()
    } else if is_playing {
        format!("♪ {}", entry.name)
    } else {
        entry.name.clone()
    };
    let shown_name = elide_middle(
        ui,
        &raw_name,
        &name_font,
        (card_rect.width() - 16.0).max(8.0),
    )
    .0;
    let name_y = preview_rect.bottom() + 14.0 * filer_scale;
    painter.text(
        Pos2::new(card_rect.center().x, name_y),
        Align2::CENTER_CENTER,
        &shown_name,
        name_font,
        if selected || is_playing {
            p.accent
        } else if is_marked {
            p.mark
        } else {
            p.text
        },
    );
    let kind_label = if entry.is_parent() {
        "親フォルダ"
    } else if entry.is_dir_like() {
        "フォルダ"
    } else if is_image {
        "画像"
    } else if fs::is_video_name(&entry.name) {
        "動画"
    } else {
        "ファイル"
    };
    let meta = if entry.is_parent() {
        kind_label.to_owned()
    } else if let Some(size) = entry.size {
        format!("{kind_label} ・ {}", format_size(size))
    } else {
        kind_label.to_owned()
    };
    painter.text(
        Pos2::new(card_rect.center().x, name_y + 19.0 * filer_scale),
        Align2::CENTER_CENTER,
        meta,
        body_font((if low_dpi_text(ui) { 11.0 } else { 10.5 }) * filer_scale),
        if selected { p.text } else { p.text_muted },
    );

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
                .filter(|entry| !entry.is_parent())
                .map(|entry| entry.path.clone())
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
    if hovered && shown_name != raw_name && !entry.is_parent() {
        response.on_hover_text(&entry.name);
    }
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
    filer_scale: f32,
    is_playing: bool,
    actions: &mut Vec<PaneAction>,
) {
    let (row_rect, response) = ui.allocate_exact_size(
        Vec2::new(ui.available_width(), filer_row_height(filer_scale)),
        Sense::click(),
    );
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

    let cols = column_geom(row_rect.left(), row_rect.right(), filer_scale);
    let name_font = body_font((if low_dpi_text(ui) { 16.0 } else { 13.5 }) * filer_scale);
    let raw_name = if entry.is_parent() {
        "..".to_owned()
    } else if is_playing {
        format!("♪ {}", entry.name)
    } else {
        entry.name.clone()
    };
    let shown_name = elide_middle(
        ui,
        &raw_name,
        &name_font,
        (cols.name_right - cols.name_left).max(8.0),
    )
    .0;
    let name_color = if on_cursor {
        p.on_accent
    } else if is_playing {
        p.accent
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

    let meta_font = body_font((if low_dpi_text(ui) { 12.0 } else { 11.0 }) * filer_scale);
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
    if hovered && shown_name != raw_name && !entry.is_parent() {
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

    fn handle_menu_command(&mut self, cmd: ContextCmd, ctx: &egui::Context) {
        match cmd {
            ContextCmd::Open => self.open_current(self.active),
            ContextCmd::View => self.do_preview(),
            ContextCmd::Edit => self.do_edit(),
            ContextCmd::OpenExternal => self.open_external_current(self.active),
            ContextCmd::Rename => self.start_rename(),
            ContextCmd::Copy => self.do_transfer(TransferOp::Copy),
            ContextCmd::Move => self.do_transfer(TransferOp::Move),
            ContextCmd::Delete => self.open_delete(false),
            ContextCmd::CopyPath => {
                let pane = self.active_pane();
                let targets = pane.targets();
                let text = if targets.is_empty() {
                    archive::display_location(&pane.path)
                } else {
                    targets
                        .iter()
                        .map(|path| archive::display_location(path))
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                ctx.copy_text(text);
                self.show_toast("パスをコピーしました", false);
            }
            ContextCmd::Reveal => {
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
            ModalAction::SubmitFileMask => self.submit_file_mask(),
            ModalAction::ClearFileMask => self.clear_file_mask(),
            ModalAction::SubmitNetwork => self.submit_network(),
            ModalAction::OpenNetworkConnect => self.open_network_connect(),
            ModalAction::SubmitRemoteConnect => self.submit_remote_connect(),
            ModalAction::OpenRemoteConnect => self.open_remote_connect(),
            ModalAction::ConnectNetworkTarget(input) => self.connect_saved_network_target(input),
            ModalAction::ConnectRemoteTarget(input) => self.connect_saved_remote_target(input),
            ModalAction::ReloadPlugins => self.reload_plugins(),
            ModalAction::OpenPluginsFolder => self.open_plugins_folder(),
            ModalAction::StopAudio => {
                if self.stop_audio_playback() {
                    self.show_toast("再生を停止しました", false);
                }
            }
            ModalAction::GotoPlayingTrack => self.goto_playing_track(),
            ModalAction::ToggleAudioLoop => self.toggle_audio_loop(),
            ModalAction::ToggleAudioPause => self.toggle_audio_pause(),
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
            ModalAction::LoadViewerMore => self.load_more_binary(),
            ModalAction::ToggleViewerVideoPause => self.toggle_viewer_video_pause(),
            ModalAction::SeekViewerVideo(position) => self.seek_viewer_video(position),
            ModalAction::SubmitArchive => self.submit_archive(),
            ModalAction::SetArchiveFormat(format) => self.set_archive_format(format),
            ModalAction::CancelArchive => {
                if let Some(job) = self.archive_job.as_mut() {
                    job.cancel_requested = true;
                    job.cancel.store(true, Ordering::Relaxed);
                }
            }
            ModalAction::SubmitCommand => self.submit_command(),
            ModalAction::CancelCommand => self.cancel_command(),
            ModalAction::ToggleCommandAppend => {
                if let Some(Modal::CommandInput(state)) = self.modal.as_mut() {
                    state.append_target = !state.append_target;
                }
            }
            ModalAction::SetTheme(theme) => self.set_theme(theme),
            ModalAction::ToggleHidden => self.toggle_hidden(),
            ModalAction::ToggleScanlines => self.toggle_scanlines(),
            ModalAction::ToggleKeyHints => self.toggle_key_hints(),
            ModalAction::SetFilerFontSize(size) => self.set_filer_font_size(size),
            ModalAction::ApplyExternalEditorPath => self.apply_external_editor_path(),
            ModalAction::UseBuiltinEditor => self.use_builtin_editor(),
            ModalAction::UseExternalEditorPreset(preset) => self.use_external_editor_preset(preset),
            ModalAction::GotoLocation(path, side) => {
                self.modal = None;
                self.active = side;
                self.navigate(side, path, None);
            }
            ModalAction::ToggleFavorite => self.toggle_current_favorite(),
            ModalAction::MoveFavorite { index, delta } => self.move_favorite(index, delta),
            ModalAction::ApplySort { side, sort } => {
                self.modal = None;
                let show_hidden = self.show_hidden;
                let changed = self.pane_mut(side).set_sort(sort, show_hidden);
                if changed {
                    self.save_settings();
                }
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
        let base =
            archive::real_anchor(&self.active_pane().path).unwrap_or_else(|| self.home.clone());
        match fs::resolve_jump(&input, &base, &self.home) {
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

    fn submit_network(&mut self) {
        let Some(input) = self.modal.as_ref().and_then(|m| match m {
            Modal::NetworkConnect { input, .. } => Some(input.trim().to_owned()),
            _ => None,
        }) else {
            return;
        };
        if input.is_empty() {
            if let Some(Modal::NetworkConnect { error, .. }) = self.modal.as_mut() {
                *error = Some("接続先を入力してください".to_owned());
            }
            return;
        }
        self.start_network_connect(input);
    }

    fn start_network_connect(&mut self, input: String) {
        let input = input.trim().to_owned();
        if input.is_empty() {
            self.show_toast("接続先を入力してください", true);
            return;
        }
        let base =
            archive::real_anchor(&self.active_pane().path).unwrap_or_else(|| self.home.clone());
        self.modal = None;
        self.network_seq = self.network_seq.wrapping_add(1).max(1);
        let request_id = self.network_seq;
        self.pending_network_input = Some(input.clone());
        let tx = self.tx.clone();
        let home = self.home.clone();
        self.show_toast("ネットワークに接続しています…", false);
        thread::spawn(move || {
            let result = fs::connect_network(&input, &base, &home);
            let _ = tx.send(AppEvent::NetworkDone { request_id, result });
        });
    }

    fn submit_remote_connect(&mut self) {
        let Some(input) = self.modal.as_ref().and_then(|m| match m {
            Modal::RemoteConnect { input, .. } => Some(input.trim().to_owned()),
            _ => None,
        }) else {
            return;
        };
        match remote::parse_target(&input) {
            Ok(location) => self.start_remote_connect(input, location),
            Err(err) => {
                if let Some(Modal::RemoteConnect { error, focus, .. }) = self.modal.as_mut() {
                    *error = Some(err);
                    *focus = true;
                }
            }
        }
    }

    fn start_remote_connect(&mut self, input: String, location: remote::RemoteLocation) {
        let input = input.trim().to_owned();
        let path = remote::encode(&location);
        let side = self.active;
        self.modal = None;
        self.connecting_remote = None;
        self.show_toast(
            format!("SSH / SCP に接続しています… {}", location.display()),
            false,
        );
        self.navigate(side, path, None);
        self.connecting_remote = Some((side, self.pane(side).seq, input));
    }

    fn connect_saved_network_target(&mut self, input: String) {
        self.modal = None;
        if !saved_network_input_is_valid(input.trim()) {
            self.show_toast("保存したネットワーク接続先を使用できません", true);
            return;
        }
        self.start_network_connect(input);
    }

    fn connect_saved_remote_target(&mut self, input: String) {
        self.modal = None;
        match remote::parse_target(input.trim()) {
            Ok(location) => self.start_remote_connect(input, location),
            Err(err) => self.show_alert("保存した SSH / SCP 接続先を使用できません", err),
        }
    }

    fn remember_network_target(&mut self, input: &str) {
        if push_saved_network_target(&mut self.config.saved_network_targets, input) {
            let _ = config::save_config(&self.config);
        }
    }

    fn remember_remote_target(&mut self, input: &str) {
        if push_saved_remote_target(&mut self.config.saved_remote_targets, input) {
            let _ = config::save_config(&self.config);
        }
    }

    fn handle_network_done(&mut self, result: Result<fs::NetworkConnection, String>) {
        let pending_input = self.pending_network_input.take();
        match result {
            Ok(fs::NetworkConnection {
                jump: JumpResult { directory, select },
                webdav_mount,
            }) => {
                if let Some(mount) = webdav_mount {
                    self.webdav_mounts.push(mount);
                }
                if let Some(input) = pending_input {
                    self.remember_network_target(&input);
                }
                self.navigate(self.active, directory, select);
                self.show_toast("ネットワークに接続しました", false);
            }
            Err(err) => {
                if self.modal.is_none() {
                    self.show_alert("ネットワークに接続できません", err);
                } else {
                    self.show_toast(err, true);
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

    fn submit_file_mask(&mut self) {
        let Some((side, input)) = self.modal.as_ref().and_then(|m| match m {
            Modal::FileMask { side, input, .. } => Some((*side, input.clone())),
            _ => None,
        }) else {
            return;
        };
        match file_mask_from_input(&input) {
            Ok(mask) => {
                let show_hidden = self.show_hidden;
                self.pane_mut(side).set_file_mask(mask, show_hidden);
                self.modal = None;
                self.save_settings();
            }
            Err(err) => {
                if let Some(Modal::FileMask { error, focus, .. }) = self.modal.as_mut() {
                    *error = Some(err);
                    *focus = true;
                }
            }
        }
    }

    fn clear_file_mask(&mut self) {
        let Some(side) = self.modal.as_ref().and_then(|m| match m {
            Modal::FileMask { side, .. } => Some(*side),
            _ => None,
        }) else {
            return;
        };
        let show_hidden = self.show_hidden;
        self.pane_mut(side)
            .set_file_mask(FileMask::default(), show_hidden);
        self.modal = None;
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
        let menu_w = 292.0;
        let item_h = 27.0;
        let sep_h = 7.0;
        let padding = 8.0;
        let content_h: f32 = entries
            .iter()
            .map(|e| match e {
                ContextItem::Item { .. } => item_h,
                ContextItem::Separator => sep_h,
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

        let mut chosen: Option<ContextCmd> = None;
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
                                ContextItem::Separator => {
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
                                ContextItem::Item { label, cmd } => {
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

    fn context_entries(&self, side: Side) -> Vec<ContextItem> {
        let pane = self.pane(side);
        let other = self.pane(side.other());
        let virtual_pane = archive::is_virtual(&pane.path);
        let virtual_other = archive::is_virtual(&other.path);
        let remote_pane = remote::is_remote(&pane.path);
        let remote_other = remote::is_remote(&other.path);
        let read_only_pane = virtual_pane || remote_pane;
        let current_row = pane.current();
        let current = pane.current_real().cloned();
        let targets = pane.targets();
        let file_like = current.as_ref().is_some_and(|entry| !entry.is_dir_like());
        let editable = current.as_ref().is_some_and(|entry| {
            matches!(entry.kind, EntryKind::File | EntryKind::Symlink) && !entry.is_dir_like()
        });
        let mut items: Vec<ContextItem> = Vec::new();
        let push_sep = |items: &mut Vec<ContextItem>| {
            if !items.is_empty() && !matches!(items.last(), Some(ContextItem::Separator)) {
                items.push(ContextItem::Separator);
            }
        };

        if current_row.is_some() {
            items.push(ContextItem::Item {
                label: "開く  (Enter)".to_owned(),
                cmd: ContextCmd::Open,
            });
        }
        if file_like {
            items.push(ContextItem::Item {
                label: "閲覧  (V)".to_owned(),
                cmd: ContextCmd::View,
            });
            if editable && !read_only_pane {
                items.push(ContextItem::Item {
                    label: "編集  (E)".to_owned(),
                    cmd: ContextCmd::Edit,
                });
            }
        }
        if current.is_some() && !read_only_pane {
            items.push(ContextItem::Item {
                label: "既定のアプリで開く  (Cmd/Ctrl+Enter)".to_owned(),
                cmd: ContextCmd::OpenExternal,
            });
        }

        if current.is_some() && !read_only_pane {
            push_sep(&mut items);
            items.push(ContextItem::Item {
                label: "名前変更  (R)".to_owned(),
                cmd: ContextCmd::Rename,
            });
        }
        if !targets.is_empty() && !virtual_pane && !virtual_other && !(remote_pane && remote_other)
        {
            push_sep(&mut items);
            items.push(ContextItem::Item {
                label: "コピー  (C)".to_owned(),
                cmd: ContextCmd::Copy,
            });
            if !remote_pane && !remote_other {
                items.push(ContextItem::Item {
                    label: "移動  (M)".to_owned(),
                    cmd: ContextCmd::Move,
                });
            }
        }
        if !targets.is_empty() && !read_only_pane {
            push_sep(&mut items);
            items.push(ContextItem::Item {
                label: "ゴミ箱へ  (D)".to_owned(),
                cmd: ContextCmd::Delete,
            });
        }

        if current_row.is_some() || !targets.is_empty() {
            push_sep(&mut items);
            items.push(ContextItem::Item {
                label: "パスをコピー".to_owned(),
                cmd: ContextCmd::CopyPath,
            });
        }
        if current.is_some() && !read_only_pane {
            items.push(ContextItem::Item {
                label: reveal_label().to_owned(),
                cmd: ContextCmd::Reveal,
            });
        }
        items
    }
}

#[derive(Clone, Debug)]
enum ContextItem {
    Item { label: String, cmd: ContextCmd },
    Separator,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContextCmd {
    Open,
    View,
    OpenExternal,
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
    fn draw_fullscreen_viewer(&mut self, ui: &mut Ui, p: &Palette) {
        let Some(mut modal) = self.modal.take() else {
            return;
        };
        let Modal::Viewer(viewer) = &mut modal else {
            self.modal = Some(modal);
            return;
        };
        let ctx = ui.ctx().clone();
        let title = format!("閲覧: {}", viewer.name);
        let mut action = None;
        let fullscreen = self.viewer_fullscreen;
        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(if fullscreen { p.bg_deep } else { p.bg })
                    .inner_margin(Margin::same(0)),
            )
            .show(ui, |ui| {
                if fullscreen {
                    ui.set_min_width(ui.available_width());
                    draw_viewer(ui, p, viewer, &mut action, true);
                } else {
                    draw_fullscreen_header(
                        ui,
                        p,
                        &title,
                        "閉じる (Enter / Esc / V / Q)",
                        &mut action,
                    );
                    Frame::new()
                        .fill(p.bg)
                        .inner_margin(Margin {
                            left: 16,
                            right: 16,
                            top: 10,
                            bottom: 12,
                        })
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            draw_viewer(ui, p, viewer, &mut action, false);
                        });
                }
            });
        self.modal = Some(modal);
        if let Some(action) = action {
            self.perform_modal_action(action, &ctx);
        }
    }

    fn draw_fullscreen_help(&mut self, ui: &mut Ui, p: &Palette) {
        let Some(mut modal) = self.modal.take() else {
            return;
        };
        let Modal::Help {
            scroll_y,
            scroll_dirty,
            scroll_to_bottom,
        } = &mut modal
        else {
            self.modal = Some(modal);
            return;
        };
        let ctx = ui.ctx().clone();
        let mut action = None;
        egui::CentralPanel::default()
            .frame(Frame::new().fill(p.bg).inner_margin(Margin::same(0)))
            .show(ui, |ui| {
                draw_fullscreen_header(
                    ui,
                    p,
                    "ヘルプ / ショートカット",
                    "閉じる (Enter / Esc)",
                    &mut action,
                );
                Frame::new()
                    .fill(p.bg)
                    .inner_margin(Margin {
                        left: 20,
                        right: 20,
                        top: 16,
                        bottom: 16,
                    })
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        let max_h = ui.available_height();
                        draw_help(ui, p, max_h, scroll_y, scroll_dirty, scroll_to_bottom);
                    });
            });
        self.modal = Some(modal);
        if let Some(action) = action {
            self.perform_modal_action(action, &ctx);
        }
    }

    fn draw_modal(&mut self, ctx: &egui::Context) {
        let Some(mut modal) = self.modal.take() else {
            return;
        };
        let p = self.palette;
        let viewport = ctx.content_rect();
        let width = modal.width().min((viewport.width() - 36.0).max(320.0));
        let dismissible = modal.dismissible();
        let title = modal.title();
        let is_progress = matches!(
            modal,
            Modal::Progress { .. } | Modal::ArchiveProgress { .. }
        );
        let max_content_h = if matches!(
            &modal,
            Modal::Menu(menu) if menu.kind == MenuKind::History
        ) {
            (viewport.height() * 0.86).clamp(240.0, 760.0)
        } else {
            (viewport.height() * 0.68).clamp(180.0, 620.0)
        };
        let show_hidden = self.show_hidden;
        let scanlines = self.scanlines;
        let show_key_hints = self.show_key_hints;
        let current_theme = self.theme;
        let filer_font_size = self.filer_font_size;
        let progress = self.transfer_progress.clone();
        let cancel_requested = self.active_job.as_ref().is_some_and(|j| j.cancel_requested);
        let archive_progress = self.archive_progress.clone();
        let archive_cancel_requested = self
            .archive_job
            .as_ref()
            .is_some_and(|job| job.cancel_requested);
        let command_cancel_requested = self
            .command_job
            .as_ref()
            .is_some_and(|job| job.cancel_requested);
        let plugin_store = self.plugins.clone();
        let audio_playing = self.audio_playback.as_ref().map(|playback| {
            (
                audio_display_title(&playback.title, &playback.artist),
                playback.player.clone(),
                playback.is_paused(),
            )
        });
        let audio_backends = plugin::audio_backend_summary();
        let audio_loop_one = self.audio_loop_one;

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
                        Modal::Help { .. } => {}
                        Modal::Settings => draw_settings(
                            ui,
                            &p,
                            show_hidden,
                            scanlines,
                            show_key_hints,
                            current_theme,
                            filer_font_size,
                            &self.config.external_editor,
                            &mut self.settings_editor_input,
                            self.settings_editor_error.as_deref(),
                            &mut action,
                        ),
                        Modal::Menu(menu) => draw_menu(ui, &p, menu, max_content_h, &mut action),
                        Modal::Sort(sort) => draw_sort(ui, &p, sort, &mut action),
                        Modal::Jump {
                            input,
                            error,
                            focus,
                        } => draw_jump(ui, &p, input, focus, error, &mut action),
                        Modal::NetworkConnect {
                            input,
                            error,
                            focus,
                        } => draw_network_connect(ui, &p, input, focus, error, &mut action),
                        Modal::RemoteConnect {
                            input,
                            error,
                            focus,
                        } => draw_remote_connect(ui, &p, input, focus, error, &mut action),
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
                        Modal::FileMask {
                            input,
                            error,
                            focus,
                            ..
                        } => draw_file_mask(ui, &p, input, focus, error, &mut action),
                        Modal::ArchiveCreate {
                            format,
                            name,
                            dest,
                            targets,
                            error,
                            focus,
                            ..
                        } => draw_archive_create(
                            ui,
                            &p,
                            *format,
                            name,
                            dest,
                            targets,
                            error.as_deref(),
                            focus,
                            &mut action,
                        ),
                        Modal::ArchiveProgress { format } => draw_progress(
                            ui,
                            &p,
                            ProgressTask::Archive(*format),
                            archive_progress.as_ref(),
                            archive_cancel_requested,
                            &mut action,
                        ),
                        Modal::Conflict {
                            op,
                            dest,
                            conflicts,
                            ..
                        } => draw_conflict(ui, &p, *op, dest, conflicts, &mut action),
                        Modal::Progress { op } => draw_progress(
                            ui,
                            &p,
                            ProgressTask::Transfer(*op),
                            progress.as_ref(),
                            cancel_requested,
                            &mut action,
                        ),
                        Modal::Viewer(_) => {}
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
                        Modal::ConfirmDelete { paths, direct } => {
                            draw_confirm_delete(ui, &p, paths, *direct, max_content_h, &mut action)
                        }
                        Modal::ConfirmQuit => draw_confirm_quit(ui, &p, &mut action),
                        Modal::Alert { message, .. } => draw_alert(ui, &p, message, &mut action),
                        Modal::CommandInput(state) => {
                            draw_command_input(ui, &p, state, &mut action)
                        }
                        Modal::CommandOutput(state) => draw_command_output(
                            ui,
                            &p,
                            state,
                            max_content_h,
                            command_cancel_requested,
                            &mut action,
                        ),
                        Modal::Plugins => draw_plugins(
                            ui,
                            &p,
                            &plugin_store,
                            audio_playing.as_ref(),
                            audio_loop_one,
                            &audio_backends,
                            max_content_h,
                            &mut action,
                        ),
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

const HELP_SECTIONS: [(&str, &[(&str, &str)]); 12] = [
    (
        "移動・ジャンプ",
        &[
            ("↑ / ↓", "カーソルを移動"),
            ("PgUp / PgDn", "ページ単位で移動"),
            ("Home / End", "先頭 / 末尾へ"),
            ("← / →", "左右のペインを移動（端のペインでは親フォルダへ）"),
            (
                "Windows: Ctrl+← / →",
                "アクティブなペインを前 / 次のドライブへ切り替え（端は反対側へ）",
            ),
            ("Tab", "左右のペインを切り替え"),
            ("O", "アクティブなペインを反対側のペインのフォルダへ移動"),
            (
                "Shift+O",
                "反対側のペインをアクティブなペインのフォルダへ移動",
            ),
            (
                "Backspace / 親へ",
                "親フォルダへ（前回のカーソル位置とスクロール位置を復元。書庫内は上の階層へ）",
            ),
            ("Enter", "フォルダ・書庫を開く / ファイルを閲覧"),
            ("Cmd/Ctrl+Enter", "既定のアプリで開く"),
            ("Shift+Enter", "フォルダ・書庫を反対側のペインで開く"),
            ("Shift+Backspace", "書庫から出る"),
            (";", "現在のフォルダを登録先に追加 / 解除"),
            (
                "H / J / L / N",
                "履歴 / 登録先 / 場所 / ネットワークへジャンプ（H は a-z / 0-9 で絞り込み、← / → で左右の履歴）",
            ),
            (
                "Windows: L → A〜Z",
                "場所メニューを開き、続けてドライブ文字を押してそのドライブへ",
            ),
            ("Alt+← / →", "履歴を戻る / 進む"),
            ("Alt+↑ / ↓", "ページ単位で移動"),
            ("Cmd/Ctrl+L", "パスを入力して移動"),
            ("Cmd/Ctrl+W", "ウインドウを閉じる"),
            ("Cmd/Ctrl+Shift+X", "左右のペインを入れ替え"),
        ],
    ),
    (
        "マーク",
        &[
            ("Space / Shift+Space", "マークして次へ / 前へ"),
            ("A / Shift+A", "ファイル / フォルダも含めマーク反転"),
            ("Cmd/Ctrl+A", "表示中の項目をすべてマーク"),
            ("Cmd/Ctrl+クリック", "マークを追加・解除"),
            ("Shift+クリック", "範囲をマーク"),
            ("Esc", "マークを解除（なければ検索の絞り込みを解除）"),
            ("F9", "パターンでマーク（*.png など）"),
            (
                "マーク中",
                "フッターにマーク数と、マークしたファイルの合計サイズを表示（フォルダは含みません）",
            ),
        ],
    ),
    (
        "ファイル操作",
        &[
            (
                "C",
                "マークした項目（なければカーソル位置）を反対側へコピー（SSH / SCP モードはアップロード / ダウンロード）",
            ),
            ("M", "反対側へ移動（SSH / SCP モードでは無効）"),
            ("P", "選択項目を ZIP / 7z に圧縮"),
            ("R", "名前を変更"),
            ("D", "ゴミ箱へ移動"),
            ("Shift+D", "完全に削除（ゴミ箱を経由しない、確認あり）"),
            ("K", "新しいフォルダ"),
            ("E", "編集（外部エディタ設定時は外部、未設定なら内蔵）"),
            ("X", "カーソル位置の項目に任意のコマンドを実行（%f / %n）"),
            ("Shift+X", "カレントフォルダでシェルを開く"),
        ],
    ),
    (
        "プラグイン / オーディオ",
        &[
            (
                "Shift+P",
                "プラグイン一覧（R 再読込 / L 1曲ループ / Space 一時停止・再開 / H 曲へ / S 停止）",
            ),
            (
                "再生バー",
                "再生中はペイン下に 1 行（曲名・経過/全体と %・プレーヤー、ループはアイコン）",
            ),
            (
                "L / H",
                "Shift+P で 1曲ループ切替 / 再生中の曲へジャンプ（H は再生中のみ）",
            ),
            (
                "曲の終了",
                "同じ一覧の次の音声へ自動で進む（末尾で停止、1曲ループ中は同じ曲）",
            ),
            (
                "自動次曲 / ループ",
                "ffplay では前の曲を 0.3 秒フェードアウトし、次の曲を 0.3 秒フェードイン",
            ),
            (
                "曲名 / 長さ",
                "ffprobe で artist - title と全体長を取得（長さがあれば % も表示）",
            ),
            (
                "Enter / V",
                "拡張子に対応するプラグインを起動（リモート音声は一時取得して再生）",
            ),
            (
                "内蔵オーディオ",
                "mp3 / flac / wav / m4a / ogg / opus / DSF / DFF など",
            ),
            (
                "SSH / SCP の音声",
                "一時ダウンロードして再生（自動次曲も順に取得）",
            ),
            ("MOD / S3M / XM / IT", "openmpt123（libopenmpt）が必要"),
            (
                "WMA",
                "ffplay (FFmpeg) / mpv / VLC が必要（afplay は非対応）",
            ),
            (
                "plugins/*.json",
                "設定フォルダの plugins に外部プラグイン定義を置き、Shift+P の R で再読み込み",
            ),
            (
                "{file} / {name} / {dir} / {ext}",
                "外部プラグインの command 引数で使える置換",
            ),
        ],
    ),
    (
        "残っている F キー",
        &[
            ("F3", "カレントパスをコピー"),
            ("F4", "カーソル位置の項目のフルパスをコピー"),
            ("F9", "パターンでマーク"),
            (
                "F1 / F2 / F5〜F8 / F10",
                "未割り当て（通常キーへ移動、カスタム用）",
            ),
        ],
    ),
    (
        "ソート",
        &[
            ("S", "ソートメニューを開く"),
            ("↑ / ↓", "並べ替えの基準を選択"),
            ("← / →", "昇順 / 降順"),
            ("Enter", "選択中の内容で適用"),
            ("F / S / T", "名前 / サイズ / 更新日時を即適用"),
            ("Esc", "キャンセル"),
        ],
    ),
    (
        "書庫（仮想フォルダ）",
        &[
            ("Enter", "zip / 7z / rar / lzh / tar / tar.gz を開く"),
            ("← / →", "左右のペインを移動（外側では書庫内の親へ）"),
            ("Backspace", "書庫内の親フォルダへ"),
            ("Shift+Backspace", "書庫から出る"),
            ("V / Enter", "書庫内のテキスト・画像を閲覧"),
            ("Shift+Enter", "書庫を反対側のペインで開く"),
        ],
    ),
    (
        "ビューア",
        &[
            ("Enter / V", "一覧で選択したファイルを内蔵ビューアで開く"),
            (
                "Enter / V / Q / Esc",
                "閉じる（検索バー表示中は Esc で検索を閉じる）",
            ),
            ("/", "検索バーを開く（テキスト / バイナリ / PDF）"),
            ("W", "テキストの折り返し表示を切り替える"),
            ("P", "Markdown をプレビュー表示 / ソース表示に切り替える"),
            ("F", "全画面表示の切替（ファイル名などを隠す）"),
            ("Enter / Shift+Enter", "検索バー内: 次へ / 前へ"),
            (
                "↑ / ↓",
                "画像表示中は前後の画像ファイルへ切替、PDF は画面内に収まっているとき前後のページ、テキスト / バイナリは 1 行スクロール（PDF の拡大時はスクロール）",
            ),
            (
                "H J K L / 矢印",
                "テキスト: スクロール・画像: 移動（↑↓ 以外）",
            ),
            (
                "バイナリ",
                "J K: 1 行 ・ PgUp/PgDn: 1 ページ ・ Home/End: 先頭/末尾（0x オフセット表示）",
            ),
            (
                "動画",
                "自動再生 ・ Space: 一時停止 / 再生 ・ ← / →: ±5秒 ・ Shift+← / →: ±30秒",
            ),
            (
                "動画の再生位置",
                "下部バーに現在 / 全体と % を表示。バーをクリック / ドラッグ、または 5秒戻る・進む・30秒戻る・進むボタンでシーク",
            ),
            ("PgUp / PgDn", "ページ単位でスクロール"),
            ("G / Shift+G", "先頭 / 末尾へ"),
            ("+ / -", "画像を拡大・縮小"),
            ("[ / ]", "画像をフィット / 100% 表示"),
            (
                "R / Shift+R",
                "画像・PDF・動画を右 / 左に 90° 回転（表示のみ）",
            ),
            (
                "PDF",
                "↑ / ↓（画面内に収まっているとき）・ PgUp / PgDn: 前 / 次のページ ・ Home / End または G / Shift+G: 最初 / 最後",
            ),
            (
                "I",
                "画像の EXIF 情報を表示 / 非表示（Esc で閉じる）",
            ),
        ],
    ),
    (
        "ネットワーク",
        &[
            (
                "N",
                "保存した接続先 / マウント済みの場所 / 新しいネットワーク・SSH / SCP 接続を選ぶ",
            ),
            (
                "保存した接続先",
                "接続に成功した SSH / SCP・ネットワーク入力を新しい順に各最大16件。選ぶと直接再接続",
            ),
            ("smb://server/share", "共有の URL（macOS など）"),
            (r"\\server\share", "UNC パス（Windows）"),
        ],
    ),
    (
        "SSH / SCP 接続モード",
        &[
            (
                "N → SSH / SCP 接続…",
                "user@host:/path などでアクティブなペインをリモートに切替（反対側はローカルのまま）",
            ),
            (
                "保存した SSH / SCP 接続先",
                "接続成功時の入力（パスワード等は含まない）を最大16件保存し、N から直接選び直せる",
            ),
            (
                "Enter / Backspace / 更新",
                "リモートのフォルダを開く / 親へ戻る / 一覧を再取得",
            ),
            (
                "C",
                "アクティブ側がローカルならアップロード、リモートならダウンロード",
            ),
            (
                "Enter / V",
                "通常のリモートファイルを一時ダウンロードして内蔵ビューアで閲覧（画像は ↑↓ で送り）",
            ),
            (
                "書庫ファイルを Enter",
                "リモートの zip / 7z / rar / lzh / tar / tar.gz を一時ダウンロードして仮想フォルダで閲覧（Backspace で元のリモートへ）",
            ),
            (
                "認証",
                "鍵・ssh-agent・~/.ssh/config のみ。パスワードは入力しません",
            ),
            (
                "読み取り専用",
                "移動・改名・削除・新規フォルダ・編集・圧縮・コマンド・外部アプリ等は無効",
            ),
        ],
    ),
    (
        "ダイアログ",
        &[
            ("↑ / ↓", "メニューの選択"),
            ("Shift+↑↓", "登録先メニューで順番を入れ替え"),
            (
                "Enter / 0〜9",
                "選択中の項目 / 登録先・場所・ネットワークの番号へ移動",
            ),
            (
                "a-z / 0-9",
                "履歴メニューで絞り込み（Backspace: 削除、Esc: クリア）",
            ),
            ("Space", "登録先メニューで現在のフォルダを登録・解除"),
            ("Esc", "閉じる / キャンセル"),
            ("O / S", "同名項目を上書き / スキップ"),
            ("Y", "ゴミ箱へ移動・完全削除・終了の確認"),
            ("1 / 2 / 3", "テーマ切替（設定）"),
            ("H / C", "隠しファイル / スキャンライン（設定）"),
            ("Enter", "パス・名前・パターンを確定"),
            ("Cmd/Ctrl+1 / 2", "圧縮形式を ZIP / 7z に切替"),
        ],
    ),
    (
        "表示・検索・その他",
        &[
            ("?", "ヘルプを開く"),
            (
                ".",
                "サムネイル表示の切替（画像をグリッド表示。ON 中はアクティブペインの1ペイン）",
            ),
            (":", "カレントペインのファイルマスク（空欄・*・*.* で解除）"),
            (
                "/",
                "ファイル名検索（部分一致で絞り込み。Enter 確定 / Esc キャンセル）",
            ),
            (
                "F",
                "全画面表示の切替（ファイラ / ビューア共通。ファイラでは上部バーとキーストリップを隠す）",
            ),
            ("Q", "終了"),
            ("Cmd/Ctrl+R", "再読み込み"),
            ("Cmd/Ctrl+Shift+H", "隠しファイルの表示切替"),
            ("Cmd/Ctrl+, / Z", "設定"),
            ("Cmd/Ctrl+S", "編集中のテキストを保存"),
            ("列見出し", "クリックで並べ替え"),
            (
                "文字を入力",
                "未割り当ての文字で先頭一致選択（日本語 IME 対応）",
            ),
            ("ダブルクリック", "開く / 書庫を開く / 閲覧"),
            ("ファイルをドロップ", "ペインへコピー"),
        ],
    ),
];

fn draw_fullscreen_header(
    ui: &mut Ui,
    p: &Palette,
    title: &str,
    close_hint: &str,
    action: &mut Option<ModalAction>,
) {
    Frame::new()
        .fill(p.panel_header)
        .stroke(Stroke::new(1.0, p.line_dim))
        .inner_margin(Margin {
            left: 18,
            right: 12,
            top: 8,
            bottom: 8,
        })
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                let title_w = (ui.available_width() - 104.0).max(80.0);
                ui.allocate_ui_with_layout(
                    Vec2::new(title_w, 24.0),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(title).font(body_font(16.0)).color(p.accent),
                            )
                            .truncate(),
                        );
                    },
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if button(
                        ui,
                        "閉じる",
                        &body_font(12.5),
                        BtnKind::Normal,
                        false,
                        true,
                        32.0,
                        14.0,
                        84.0,
                        p,
                    )
                    .on_hover_text(close_hint)
                    .clicked()
                    {
                        *action = Some(ModalAction::Close);
                    }
                });
            });
        });
}

fn draw_help(
    ui: &mut Ui,
    p: &Palette,
    max_h: f32,
    scroll_y: &mut f32,
    scroll_dirty: &mut bool,
    scroll_to_bottom: &mut bool,
) {
    let mut scroll = ScrollArea::vertical()
        .id_salt("help-scroll")
        .max_height(max_h)
        .auto_shrink([false, false]);
    if *scroll_dirty {
        scroll = scroll.vertical_scroll_offset(*scroll_y);
    }
    let output = scroll.show(ui, |ui| {
        ui.label(
            RichText::new("キーボードだけで、速く。")
                .font(display_font(13.0))
                .color(p.accent),
        );
        ui.label(
            RichText::new("↑↓ / PgUp・PgDn: スクロール ・ Enter / Esc: 閉じる")
                .font(body_font(11.0))
                .color(p.text_muted),
        );
        ui.add_space(10.0);
        for (section, rows) in HELP_SECTIONS {
            ui.label(RichText::new(section).font(body_font(13.0)).color(p.mark));
            ui.add_space(4.0);
            for &(key, desc) in rows {
                ui.horizontal(|ui| {
                    ui.add_sized(
                        [196.0, 21.0],
                        egui::Label::new(
                            RichText::new(key).font(mono_font(12.0)).color(p.accent),
                        )
                        .truncate(),
                    );
                    ui.add(egui::Label::new(
                        RichText::new(desc).font(body_font(13.0)).color(p.text),
                    ));
                });
            }
            ui.add_space(12.0);
        }
        ui.label(
            RichText::new(
                "Mac で残っている F キーを押すときは、Fn キーも一緒に押します。書庫内の項目は読み取り専用です。",
            )
            .font(body_font(11.5))
            .color(p.text_muted),
        );
    });
    if *scroll_to_bottom {
        *scroll_y = (output.content_size.y - output.inner_rect.height()).max(0.0);
        *scroll_to_bottom = false;
        *scroll_dirty = true;
        ui.ctx().request_repaint();
    } else {
        *scroll_y = output.state.clamped_offset().y;
        *scroll_dirty = false;
    }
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

fn editor_path_example() -> &'static str {
    if cfg!(target_os = "macos") {
        "例: /Applications/Visual Studio Code.app ・ /usr/local/bin/code"
    } else if cfg!(windows) {
        r"例: C:\Program Files\Microsoft VS Code\Code.exe"
    } else {
        "例: /usr/bin/code ・ /usr/bin/zed"
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_settings(
    ui: &mut Ui,
    p: &Palette,
    show_hidden: bool,
    scanlines: bool,
    show_key_hints: bool,
    current_theme: ThemeName,
    current_filer_font_size: FilerFontSize,
    external_editor: &str,
    editor_input: &mut String,
    editor_error: Option<&str>,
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
    ui.horizontal(|ui| {
        ui.label(
            RichText::new("ファイル一覧の文字サイズ")
                .font(body_font(12.0))
                .color(p.text),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            for size in FilerFontSize::ALL.into_iter().rev() {
                let selected = current_filer_font_size == size;
                if button(
                    ui,
                    size.label(),
                    &body_font(11.0),
                    BtnKind::Normal,
                    selected,
                    true,
                    24.0,
                    8.0,
                    42.0,
                    p,
                )
                .on_hover_text(format!(
                    "{}（{}%）",
                    size.label(),
                    (size.scale() * 100.0).round() as u32
                ))
                .clicked()
                    && !selected
                {
                    *action = Some(ModalAction::SetFilerFontSize(size));
                }
            }
        });
    });
    ui.add_space(4.0);
    if toggle_row(ui, "隠しファイルを表示", show_hidden, p) {
        *action = Some(ModalAction::ToggleHidden);
    }
    if toggle_row(ui, "CRT スキャンライン", scanlines, p) {
        *action = Some(ModalAction::ToggleScanlines);
    }
    if toggle_row(ui, "画面最下部にキーの説明を表示", show_key_hints, p) {
        *action = Some(ModalAction::ToggleKeyHints);
    }
    ui.add_space(14.0);
    ui.label(
        RichText::new("外部エディタ")
            .font(body_font(12.0))
            .color(p.mark),
    );
    ui.add_space(4.0);
    ui.label(
        RichText::new("E または右クリックの「編集」で使用。空欄なら内蔵エディタ。")
            .font(body_font(11.0))
            .color(p.text_muted),
    );
    ui.add_space(4.0);
    let vscode_path = fs::find_editor_preset(EditorPreset::VsCode)
        .map(|path| path.to_string_lossy().into_owned());
    let zed_path =
        fs::find_editor_preset(EditorPreset::Zed).map(|path| path.to_string_lossy().into_owned());
    let builtin_active = external_editor.trim().is_empty();
    let vscode_active = vscode_path.as_deref() == Some(external_editor);
    let zed_active = zed_path.as_deref() == Some(external_editor);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        if button(
            ui,
            "内蔵",
            &body_font(12.0),
            BtnKind::Normal,
            builtin_active,
            true,
            28.0,
            12.0,
            64.0,
            p,
        )
        .on_hover_text("内蔵エディタを使う")
        .clicked()
        {
            *action = Some(ModalAction::UseBuiltinEditor);
        }
        let vscode = button(
            ui,
            "VS Code",
            &body_font(12.0),
            BtnKind::Normal,
            vscode_active,
            true,
            28.0,
            12.0,
            82.0,
            p,
        )
        .on_hover_text(match &vscode_path {
            Some(path) => format!("検出: {path}"),
            None => "VS Code が見つかりません。フルパスを入力してください".to_owned(),
        });
        if vscode.clicked() {
            *action = Some(ModalAction::UseExternalEditorPreset(EditorPreset::VsCode));
        }
        let zed = button(
            ui,
            "Zed",
            &body_font(12.0),
            BtnKind::Normal,
            zed_active,
            true,
            28.0,
            12.0,
            64.0,
            p,
        )
        .on_hover_text(match &zed_path {
            Some(path) => format!("検出: {path}"),
            None => "Zed が見つかりません。フルパスを入力してください".to_owned(),
        });
        if zed.clicked() {
            *action = Some(ModalAction::UseExternalEditorPreset(EditorPreset::Zed));
        }
    });
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        let apply_w = 66.0;
        let field_w = (ui.available_width() - apply_w - 8.0).max(80.0);
        ui.add_sized(
            [field_w, 32.0],
            TextEdit::singleline(editor_input)
                .id(Id::unique("settings-editor-path"))
                .font(body_font(12.0))
                .margin(Margin::symmetric(8, 6))
                .hint_text(editor_path_example()),
        );
        if button(
            ui,
            "適用",
            &body_font(12.0),
            BtnKind::Primary,
            false,
            true,
            28.0,
            12.0,
            apply_w,
            p,
        )
        .clicked()
        {
            *action = Some(ModalAction::ApplyExternalEditorPath);
        }
    });
    ui.add_space(4.0);
    if let Some(err) = editor_error {
        ui.add(egui::Label::new(RichText::new(err).font(body_font(11.0)).color(p.danger)).wrap());
    } else if editor_input.trim() != external_editor.trim() {
        ui.label(
            RichText::new("未適用の変更があります（Enter / 適用）")
                .font(body_font(11.0))
                .color(p.mark),
        );
    } else if builtin_active {
        ui.label(
            RichText::new("現在: 内蔵エディタ")
                .font(body_font(11.0))
                .color(p.text_muted),
        );
    } else {
        let text = format!("現在: {external_editor}");
        ui.add(
            egui::Label::new(
                RichText::new(&text)
                    .font(body_font(11.0))
                    .color(p.text_muted),
            )
            .truncate(),
        )
        .on_hover_text(external_editor);
    }
    ui.add_space(12.0);
    ui.label(
        RichText::new("1 / 2 / 3: テーマ ・ H: 隠し ・ C: スキャンライン ・ Esc: 閉じる")
            .font(body_font(11.0))
            .color(p.text_muted),
    );
    ui.add_space(2.0);
    ui.label(
        RichText::new("変更は保存されます。パスは Enter または「適用」で保存。")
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

fn draw_menu(
    ui: &mut Ui,
    p: &Palette,
    menu: &mut MenuModal,
    max_h: f32,
    action: &mut Option<ModalAction>,
) {
    ui.label(
        RichText::new(menu.kind.hint())
            .font(body_font(12.0))
            .color(p.text_muted),
    );
    ui.add_space(4.0);
    if menu.kind == MenuKind::History {
        Frame::new()
            .fill(p.bg_deep)
            .stroke(Stroke::new(1.0, p.line_dim))
            .inner_margin(Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("絞り込み")
                            .font(body_font(11.0))
                            .color(p.mark),
                    );
                    if menu.history_filter.is_empty() {
                        ui.label(
                            RichText::new("a-z / 0-9")
                                .font(body_font(11.0))
                                .color(p.text_dim),
                        );
                    } else {
                        ui.label(
                            RichText::new(&menu.history_filter)
                                .font(mono_font(12.0))
                                .color(p.text),
                        );
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!(
                                "{} / {} 件",
                                menu.entries.len(),
                                menu.history_all.len()
                            ))
                            .font(body_font(10.5))
                            .color(p.text_muted),
                        );
                    });
                });
            });
        ui.add_space(6.0);
    }
    let kind = menu.kind;
    let history_filter_active = !menu.history_filter.is_empty();
    let entries_len = menu.entries.len();
    let selected_now = menu.selected;
    let reset_scroll = menu.scroll_reset;
    let scroll_selected = menu.scroll_selected;
    let scroll_y = menu.scroll_y;
    let list_h = if kind == MenuKind::Favorites {
        (max_h - 230.0).clamp(100.0, 360.0)
    } else if kind == MenuKind::History {
        (max_h - 190.0).clamp(120.0, 560.0)
    } else {
        (max_h - 150.0).clamp(120.0, 430.0)
    };
    let mut chosen: Option<(usize, MenuTarget)> = None;
    if entries_len == 0 {
        let text = match kind {
            MenuKind::Favorites => "登録されたフォルダはまだありません。",
            MenuKind::History if history_filter_active => "一致する履歴がありません。",
            MenuKind::History => {
                "このペインの履歴はありません。← / → で左右の履歴を切り替えできます。"
            }
            MenuKind::Places => "場所が見つかりません。",
            MenuKind::Network => "ネットワークの場所はまだありません。",
        };
        ui.label(
            RichText::new(text)
                .font(body_font(13.0))
                .color(p.text_muted),
        );
        menu.scroll_y = 0.0;
    } else {
        let target_offset = menu_scroll_target_y(
            selected_now,
            scroll_y,
            list_h,
            reset_scroll,
            scroll_selected,
        );
        let mut scroll = ScrollArea::vertical()
            .id_salt("spearmint-menu-scroll")
            .max_height(list_h)
            .auto_shrink([false, true]);
        if let Some(y) = target_offset {
            scroll = scroll.vertical_scroll_offset(y);
        }
        let entries = &menu.entries;
        let old_spacing = ui.spacing().item_spacing.y;
        ui.spacing_mut().item_spacing.y = 0.0;
        // Only lay out rows intersecting the viewport. This keeps menus with
        // up to 256 history entries cheap to paint and scroll.
        let output = scroll.show_rows(ui, MENU_ROW_H, entries.len(), |ui, range| {
            for index in range {
                let entry = &entries[index];
                let width = ui.available_width();
                let (rect, response) =
                    ui.allocate_exact_size(Vec2::new(width, MENU_ROW_H), Sense::click());
                let selected = index == selected_now;
                let hovered = response.hovered();
                let bg = if selected {
                    p.accent
                } else if hovered {
                    p.accent_deep
                } else {
                    p.panel
                };
                let painter = ui.painter().with_clip_rect(rect);
                painter.rect_filled(rect, 0.0, bg);
                painter.line_segment(
                    [rect.left_bottom(), rect.right_bottom()],
                    Stroke::new(1.0, p.line_dim),
                );
                let icon_rect = Rect::from_center_size(
                    Pos2::new(rect.left() + 24.0, rect.center().y),
                    Vec2::new(16.0, 16.0),
                );
                sprites::draw_entry_icon(
                    &painter,
                    icon_rect,
                    "folder",
                    EntryKind::Directory,
                    false,
                    selected,
                    bg,
                    p,
                );
                let show_number = kind != MenuKind::History && index < 10;
                let reserve = if show_number { 28.0 } else { 12.0 };
                let max_w = (width - 44.0 - reserve).max(40.0);
                let label_font = body_font(13.0);
                let hint_font = body_font(10.5);
                let label = elide_middle(ui, &entry.label, &label_font, max_w).0;
                let hint = elide_start(ui, &entry.hint, &hint_font, max_w);
                let label_color = if selected { p.on_accent } else { p.text };
                let hint_color = if selected { p.on_accent } else { p.text_muted };
                painter.text(
                    Pos2::new(rect.left() + 44.0, rect.center().y - 7.0),
                    Align2::LEFT_CENTER,
                    label,
                    label_font,
                    label_color,
                );
                painter.text(
                    Pos2::new(rect.left() + 44.0, rect.center().y + 9.0),
                    Align2::LEFT_CENTER,
                    hint,
                    hint_font,
                    hint_color,
                );
                if show_number {
                    painter.text(
                        Pos2::new(rect.right() - 14.0, rect.center().y),
                        Align2::RIGHT_CENTER,
                        index.to_string(),
                        display_font(10.0),
                        if selected { p.on_accent } else { p.accent },
                    );
                }
                if hovered {
                    ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                }
                if response.clicked() {
                    chosen = Some((index, entry.target.clone()));
                }
            }
        });
        ui.spacing_mut().item_spacing.y = old_spacing;
        menu.scroll_y = output.state.clamped_offset().y;
    }
    menu.scroll_reset = false;
    menu.scroll_selected = false;
    if let Some((index, target)) = chosen {
        menu.selected = index;
        *action = Some(menu_target_action(&target, menu.active_side));
    }

    if menu.kind == MenuKind::Favorites {
        ui.add_space(8.0);
        Frame::new()
            .fill(p.panel_header)
            .stroke(Stroke::new(1.0, p.line_dim))
            .inner_margin(Margin::symmetric(12, 10))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(
                    RichText::new("現在のフォルダ")
                        .font(body_font(11.0))
                        .color(p.text_muted),
                );
                ui.add_space(2.0);
                if let Some(current) = &menu.current {
                    ui.add(
                        egui::Label::new(
                            RichText::new(current.to_string_lossy())
                                .font(mono_font(10.5))
                                .color(p.text),
                        )
                        .wrap(),
                    );
                    ui.add_space(4.0);
                    let label = if menu.current_registered {
                        "登録を解除  (Space)"
                    } else {
                        "現在のフォルダを登録  (Space)"
                    };
                    if button(
                        ui,
                        label,
                        &body_font(12.0),
                        BtnKind::Normal,
                        menu.current_registered,
                        true,
                        28.0,
                        10.0,
                        0.0,
                        p,
                    )
                    .clicked()
                    {
                        *action = Some(ModalAction::ToggleFavorite);
                    }
                } else {
                    ui.label(
                        RichText::new("書庫内のフォルダは登録できません。")
                            .font(body_font(12.0))
                            .color(p.text_muted),
                    );
                }
                if let Some(err) = &menu.error {
                    ui.add_space(4.0);
                    ui.label(RichText::new(err).font(body_font(11.5)).color(p.danger));
                }
            });
    } else if let Some(err) = &menu.error {
        ui.add_space(6.0);
        ui.label(RichText::new(err).font(body_font(11.5)).color(p.danger));
    }

    let hint = match menu.kind {
        MenuKind::Favorites => {
            "↑↓: 選択 ・ Shift+↑↓: 並べ替え ・ Enter / 0〜9: 移動 ・ Space: 登録/解除 ・ Esc: 閉じる"
        }
        MenuKind::History => {
            "↑↓: 選択 ・ ←→/横スクロール: 左右履歴 ・ a-z/0-9: 絞り込み ・ Enter: 移動 ・ Esc: 戻る"
        }
        MenuKind::Places if cfg!(windows) => {
            "↑↓: 選択 ・ A〜Z: ドライブへ ・ Enter / 0〜9: 移動 ・ Esc: 閉じる"
        }
        MenuKind::Places => "↑↓: 選択 ・ Enter / 0〜9: 移動 ・ Esc: 閉じる",
        MenuKind::Network => "↑↓: 選択 ・ Enter / 0〜9: 移動 / 接続 ・ Esc: 閉じる",
    };
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        ui.label(RichText::new(hint).font(body_font(10.5)).color(p.text_dim));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if dialog_button(ui, "閉じる", BtnKind::Normal, p) {
                *action = Some(ModalAction::Close);
            }
        });
    });
}

fn draw_sort(ui: &mut Ui, p: &Palette, sort: &mut SortModal, action: &mut Option<ModalAction>) {
    ui.label(
        RichText::new("並べ替えの基準を選び、← / → で昇順・降順を切り替えてください。")
            .font(body_font(12.0))
            .color(p.text_muted),
    );
    ui.add_space(8.0);
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        for key in SORT_KEYS {
            let width = ui.available_width();
            let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 48.0), Sense::click());
            let selected = sort.key == key;
            let hovered = response.hovered();
            let bg = if selected {
                p.accent
            } else if hovered {
                p.accent_deep
            } else {
                p.panel
            };
            let fg = if selected { p.on_accent } else { p.text };
            let muted = if selected { p.on_accent } else { p.text_muted };
            let painter = ui.painter().with_clip_rect(rect);
            painter.rect_filled(rect, 0.0, bg);
            painter.line_segment(
                [rect.left_bottom(), rect.right_bottom()],
                Stroke::new(1.0, p.line_dim),
            );
            painter.text(
                Pos2::new(rect.left() + 16.0, rect.center().y - 7.0),
                Align2::LEFT_CENTER,
                sort_key_label(key),
                body_font(13.0),
                fg,
            );
            painter.text(
                Pos2::new(rect.left() + 16.0, rect.center().y + 9.0),
                Align2::LEFT_CENTER,
                sort_key_description(key),
                body_font(10.5),
                muted,
            );
            let key_rect = Rect::from_center_size(
                Pos2::new(rect.right() - 24.0, rect.center().y),
                Vec2::new(24.0, 22.0),
            );
            painter.rect_filled(key_rect, 0.0, p.bg_deep);
            painter.rect_stroke(
                key_rect,
                0.0,
                Stroke::new(1.0, p.line_dim),
                StrokeKind::Inside,
            );
            painter.text(
                key_rect.center(),
                Align2::CENTER_CENTER,
                sort_key_shortcut(key),
                display_font(10.0),
                p.accent,
            );
            if hovered {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            if response.clicked() {
                sort.key = key;
            }
        }
    });
    ui.add_space(12.0);
    ui.horizontal(|ui| {
        ui.label(
            RichText::new("並び順")
                .font(body_font(11.0))
                .color(p.text_muted),
        );
        if button(
            ui,
            "昇順  (←)",
            &body_font(12.0),
            BtnKind::Normal,
            !sort.descending,
            true,
            28.0,
            10.0,
            96.0,
            p,
        )
        .clicked()
        {
            sort.descending = false;
        }
        if button(
            ui,
            "降順  (→)",
            &body_font(12.0),
            BtnKind::Normal,
            sort.descending,
            true,
            28.0,
            10.0,
            96.0,
            p,
        )
        .clicked()
        {
            sort.descending = true;
        }
    });
    ui.add_space(12.0);
    ui.label(
        RichText::new("↑↓: 項目 ・ ← / →: 並び順 ・ Enter: 適用 ・ F / S / T: 即適用")
            .font(body_font(10.5))
            .color(p.text_dim),
    );
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if dialog_button(ui, "適用 (Enter)", BtnKind::Primary, p) {
                *action = Some(ModalAction::ApplySort {
                    side: sort.side,
                    sort: sort.spec(),
                });
            }
            if dialog_button(ui, "キャンセル", BtnKind::Normal, p) {
                *action = Some(ModalAction::Close);
            }
        });
    });
}

fn network_connect_hint() -> &'static str {
    if cfg!(target_os = "macos") {
        "smb://server/share ・ webdav://server/share など"
    } else if cfg!(windows) {
        r"\\server\share ・ smb://server/share"
    } else {
        "smb://server/share ・ webdav://server/share など（GVFS）"
    }
}

fn network_input_example() -> &'static str {
    if cfg!(target_os = "macos") {
        "例: smb://server/share ・ webdav://server/share"
    } else if cfg!(windows) {
        r"例: \\server\share ・ smb://server/share"
    } else {
        "例: smb://server/share ・ webdav://server/share ・ /run/user/.../gvfs/..."
    }
}

fn network_platform_hint() -> &'static str {
    if cfg!(target_os = "macos") {
        "SMB / AFP / NFS は OS の認証画面で接続します。webdav:// / webdavs:// は URL に user:password@ を含めると認証できます（省略時は匿名）。"
    } else if cfg!(windows) {
        r"UNC パス（\\server\share）または smb://。既存の資格情報で接続できる共有に使えます。WebDAV は未対応です。"
    } else {
        "smb:// や webdav:// は gio (GVFS) で接続します。マウント済みのパスも入力できます。"
    }
}

fn draw_network_connect(
    ui: &mut Ui,
    p: &Palette,
    input: &mut String,
    focus: &mut bool,
    error: &Option<String>,
    action: &mut Option<ModalAction>,
) {
    ui.label(
        RichText::new("ネットワークの共有やサーバー")
            .font(body_font(12.0))
            .color(p.text_muted),
    );
    ui.add_space(6.0);
    let mut output = TextEdit::singleline(input)
        .id(Id::unique("modal-network-input"))
        .font(body_font(14.0))
        .desired_width(f32::INFINITY)
        .margin(Margin::symmetric(10, 9))
        .hint_text(network_input_example())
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
        RichText::new(network_platform_hint())
            .font(body_font(11.0))
            .color(p.text_muted),
    );
    ui.add_space(14.0);
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if dialog_button(ui, "接続", BtnKind::Primary, p) {
                *action = Some(ModalAction::SubmitNetwork);
            }
            if dialog_button(ui, "キャンセル", BtnKind::Normal, p) {
                *action = Some(ModalAction::Close);
            }
        });
    });
}

fn draw_remote_connect(
    ui: &mut Ui,
    p: &Palette,
    input: &mut String,
    focus: &mut bool,
    error: &Option<String>,
    action: &mut Option<ModalAction>,
) {
    ui.label(
        RichText::new("SSH / SCP の接続先（アクティブなペインに開きます）")
            .font(body_font(12.0))
            .color(p.text_muted),
    );
    ui.add_space(6.0);
    let mut output = TextEdit::singleline(input)
        .id(Id::unique("modal-remote-input"))
        .font(body_font(14.0))
        .desired_width(f32::INFINITY)
        .margin(Margin::symmetric(10, 9))
        .hint_text("例: user@host:/var/www ・ ssh://user@host:2222/path ・ user@host")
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
    ui.add(
        egui::Label::new(
            RichText::new(
                "鍵・ssh-agent・~/.ssh/config の設定で接続します。パスワードは入力しません。初回は ssh コマンドで known_hosts にホストを登録してください。",
            )
            .font(body_font(11.0))
            .color(p.text_muted),
        )
        .wrap(),
    );
    ui.add_space(8.0);
    ui.label(
        RichText::new(
            "反対側のペインはローカルのままです。C でアップロード / ダウンロードします。",
        )
        .font(body_font(11.0))
        .color(p.text_muted),
    );
    ui.add_space(14.0);
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if dialog_button(ui, "接続", BtnKind::Primary, p) {
                *action = Some(ModalAction::SubmitRemoteConnect);
            }
            if dialog_button(ui, "キャンセル", BtnKind::Normal, p) {
                *action = Some(ModalAction::Close);
            }
        });
    });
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

fn draw_file_mask(
    ui: &mut Ui,
    p: &Palette,
    input: &mut String,
    focus: &mut bool,
    error: &Option<String>,
    action: &mut Option<ModalAction>,
) {
    ui.label(
        RichText::new("このペインに表示するファイル名のパターン（カンマ区切り）")
            .font(body_font(12.0))
            .color(p.text_muted),
    );
    ui.add_space(6.0);
    let mut output = TextEdit::singleline(input)
        .id(Id::unique("modal-file-mask-input"))
        .font(mono_font(14.0))
        .desired_width(f32::INFINITY)
        .margin(Margin::symmetric(10, 9))
        .hint_text("例: *.pdf, *.png ・ 空欄で解除")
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
        RichText::new("空欄・*・*.* ですべて表示。フォルダは常に表示されます。")
            .font(body_font(11.0))
            .color(p.text_muted),
    );
    ui.label(
        RichText::new("* は任意の文字列、? は 1 文字。大文字・小文字は区別しません。")
            .font(body_font(11.0))
            .color(p.text_muted),
    );
    ui.label(
        RichText::new("このマスクはこのペインだけに適用され、フォルダを移動しても保持されます。")
            .font(body_font(11.0))
            .color(p.text_muted),
    );
    ui.add_space(14.0);
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if dialog_button(ui, "適用", BtnKind::Primary, p) {
                *action = Some(ModalAction::SubmitFileMask);
            }
            if dialog_button(ui, "すべて表示", BtnKind::Normal, p) {
                *action = Some(ModalAction::ClearFileMask);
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

#[allow(clippy::too_many_arguments)]
fn draw_archive_create(
    ui: &mut Ui,
    p: &Palette,
    format: archive::CompressionFormat,
    name: &mut String,
    dest: &Path,
    targets: &[PathBuf],
    error: Option<&str>,
    focus: &mut bool,
    action: &mut Option<ModalAction>,
) {
    ui.label(RichText::new("形式").font(body_font(12.0)).color(p.mark));
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        for (candidate, shortcut) in [
            (archive::CompressionFormat::Zip, "Cmd/Ctrl+1"),
            (archive::CompressionFormat::SevenZ, "Cmd/Ctrl+2"),
        ] {
            if button(
                ui,
                candidate.label(),
                &body_font(12.0),
                BtnKind::Normal,
                format == candidate,
                true,
                30.0,
                14.0,
                92.0,
                p,
            )
            .on_hover_text(format!("{} 形式 ({shortcut})", candidate.label()))
            .clicked()
            {
                *action = Some(ModalAction::SetArchiveFormat(candidate));
            }
        }
    });
    ui.add_space(4.0);
    ui.label(
        RichText::new("ZIP は汎用、7z は LZMA2 で高圧縮。")
            .font(body_font(11.0))
            .color(p.text_muted),
    );
    ui.add_space(14.0);
    ui.label(
        RichText::new("ファイル名")
            .font(body_font(12.0))
            .color(p.mark),
    );
    ui.add_space(4.0);
    let mut output = TextEdit::singleline(name)
        .id(Id::unique("archive-create-name"))
        .font(body_font(14.0))
        .desired_width(f32::INFINITY)
        .margin(Margin::symmetric(10, 9))
        .hint_text("例: archive.zip")
        .show(ui);
    if *focus {
        focus_text_edit(&mut output, ui, true);
        *focus = false;
    }
    ui.add_space(6.0);
    let dest_text = format!("保存先: {}", dest.display());
    ui.add(
        egui::Label::new(
            RichText::new(&dest_text)
                .font(body_font(11.0))
                .color(p.text_muted),
        )
        .truncate(),
    )
    .on_hover_text(&dest_text);
    let names: Vec<String> = targets
        .iter()
        .filter_map(|path| path.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .collect();
    let target_summary = if targets.len() == 1 {
        format!(
            "対象: {}",
            names.first().map(String::as_str).unwrap_or("(項目)")
        )
    } else {
        format!("対象: {} 件", targets.len())
    };
    let target_detail = format!(
        "対象:
{}",
        names.join(
            "
"
        )
    );
    ui.add(
        egui::Label::new(
            RichText::new(&target_summary)
                .font(body_font(11.0))
                .color(p.text_muted),
        )
        .truncate(),
    )
    .on_hover_text(&target_detail);
    if let Some(err) = error {
        ui.add_space(6.0);
        ui.add(egui::Label::new(RichText::new(err).font(body_font(12.0)).color(p.danger)).wrap());
    }
    ui.add_space(8.0);
    ui.label(
        RichText::new(
            "マークした項目をまとめます（マークがなければカーソル位置）。\n拡張子は形式に合わせて自動で付きます。",
        )
        .font(body_font(11.0))
        .color(p.text_muted),
    );
    ui.add_space(6.0);
    ui.label(
        RichText::new("Cmd/Ctrl+1: ZIP ・ Cmd/Ctrl+2: 7z ・ Enter: 圧縮 ・ Esc: キャンセル")
            .font(body_font(11.0))
            .color(p.text_muted),
    );
    ui.add_space(14.0);
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if dialog_button(ui, "圧縮", BtnKind::Primary, p) {
                *action = Some(ModalAction::SubmitArchive);
            }
            if dialog_button(ui, "キャンセル", BtnKind::Normal, p) {
                *action = Some(ModalAction::Close);
            }
        });
    });
}

#[derive(Clone, Copy, Debug)]
enum ProgressTask {
    Transfer(TransferOp),
    Archive(archive::CompressionFormat),
}

impl ProgressTask {
    fn verb(self) -> &'static str {
        match self {
            ProgressTask::Transfer(op) => op.verb(),
            ProgressTask::Archive(format) => format.verb(),
        }
    }

    fn cancel_action(self) -> ModalAction {
        match self {
            ProgressTask::Transfer(_) => ModalAction::CancelTransfer,
            ProgressTask::Archive(_) => ModalAction::CancelArchive,
        }
    }
}

fn draw_progress(
    ui: &mut Ui,
    p: &Palette,
    task: ProgressTask,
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
                *action = Some(task.cancel_action());
            }
            ui.label(
                RichText::new(format!("{}を実行中", task.verb()))
                    .font(body_font(11.0))
                    .color(p.text_muted),
            );
        });
    });
}

fn find_text_matches(text: &str, query: &str) -> Vec<TextSearchMatch> {
    if query.is_empty() {
        return Vec::new();
    }
    let needle = query.to_ascii_lowercase();
    let mut matches = Vec::new();
    for (line_index, line) in text.lines().enumerate() {
        let haystack = line.to_ascii_lowercase();
        let mut from = 0usize;
        while from + needle.len() <= haystack.len() {
            let Some(relative) = haystack[from..].find(&needle) else {
                break;
            };
            let start = from + relative;
            matches.push(TextSearchMatch { line: line_index });
            from = start + needle.len();
        }
    }
    matches
}

fn find_pdf_matches(pages: &[fs::PdfTextPage], query: &str) -> Vec<PdfSearchMatch> {
    let needle: Vec<char> = query
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .map(|ch| ch.to_ascii_lowercase())
        .collect();
    if needle.is_empty() {
        return Vec::new();
    }
    let mut matches = Vec::new();
    for (page_index, page) in pages.iter().enumerate() {
        let haystack: Vec<(char, usize)> = page
            .text
            .chars()
            .enumerate()
            .filter(|(_, ch)| !ch.is_whitespace())
            .map(|(index, ch)| (ch.to_ascii_lowercase(), index))
            .collect();
        let mut start = 0usize;
        while start + needle.len() <= haystack.len() {
            let found = haystack[start..start + needle.len()]
                .iter()
                .map(|(ch, _)| *ch)
                .eq(needle.iter().copied());
            if found {
                let text_start = haystack[start].1;
                let text_end = haystack[start + needle.len() - 1].1 + 1;
                let mut boxes: Vec<[f32; 4]> = Vec::new();
                for bounds in page.bounds.get(text_start..text_end).into_iter().flatten() {
                    let Some(bounds) = *bounds else {
                        continue;
                    };
                    if let Some(last) = boxes.last_mut() {
                        let overlap = (last[3].min(bounds[3]) - last[1].max(bounds[1])).max(0.0);
                        let smaller_height = (last[3] - last[1]).min(bounds[3] - bounds[1]);
                        if overlap > smaller_height * 0.25 {
                            last[0] = last[0].min(bounds[0]);
                            last[1] = last[1].min(bounds[1]);
                            last[2] = last[2].max(bounds[2]);
                            last[3] = last[3].max(bounds[3]);
                            continue;
                        }
                    }
                    boxes.push(bounds);
                }
                matches.push(PdfSearchMatch { page_index, boxes });
                start += needle.len();
            } else {
                start += 1;
            }
        }
    }
    matches
}

fn apply_pdf_search(viewer: &mut ViewerState, forward: bool) -> Option<usize> {
    let query = viewer.search.query.clone();
    if query.is_empty() {
        viewer.search.pdf_query.clear();
        viewer.search.pdf_matches.clear();
        viewer.search.pdf_current = None;
        viewer.search.status = Some("検索文字列を入力してください".to_owned());
        viewer.search.error = true;
        return None;
    }
    let ViewerContent::Pdf(pdf) = &viewer.content else {
        return None;
    };
    let page_on_screen = pdf
        .pending
        .map_or(pdf.page_index, |pending| pending.page_index);
    if viewer.search.pdf_query != query {
        viewer.search.pdf_matches = pdf
            .search_text
            .as_ref()
            .map_or_else(Vec::new, |pages| find_pdf_matches(pages, &query));
        viewer.search.pdf_query = query;
        viewer.search.pdf_current = None;
    }
    let len = viewer.search.pdf_matches.len();
    if len == 0 {
        viewer.search.pdf_current = None;
        viewer.search.status = Some("見つかりません".to_owned());
        viewer.search.error = true;
        return None;
    }
    let index = if forward {
        match viewer.search.pdf_current {
            Some(index) if index < len => (index + 1) % len,
            _ => viewer
                .search
                .pdf_matches
                .iter()
                .position(|found| found.page_index >= page_on_screen)
                .unwrap_or(0),
        }
    } else {
        match viewer.search.pdf_current {
            Some(index) if index < len => (index + len - 1) % len,
            _ => viewer
                .search
                .pdf_matches
                .iter()
                .rposition(|found| found.page_index < page_on_screen)
                .unwrap_or(len - 1),
        }
    };
    let target_page = viewer.search.pdf_matches[index].page_index;
    viewer.search.pdf_current = Some(index);
    viewer.search.status = Some(format!("{} / {} 件", index + 1, len));
    viewer.search.error = false;
    (page_on_screen != target_page).then_some(target_page)
}

fn viewer_is_searchable(viewer: &ViewerState) -> bool {
    match viewer.content {
        ViewerContent::Text(_) => !viewer.markdown_preview_active(),
        ViewerContent::Binary(_) => true,
        ViewerContent::Pdf(_) => true,
        _ => false,
    }
}

/// Viewer shortcuts such as F and `/` must not run while another modal owns
/// the keyboard (for example, F applies name sorting in the `S` menu).
fn viewer_shortcuts_apply(modal: &Option<Modal>) -> bool {
    matches!(modal, Some(Modal::Viewer(_)))
}

fn is_markdown_name(name: &str) -> bool {
    matches!(
        name.rsplit_once('.')
            .map(|(_, extension)| extension.to_ascii_lowercase())
            .as_deref(),
        Some("md" | "markdown" | "mdown" | "mkd" | "mkdn")
    )
}

fn markdown_image_base_uri(path: &Path) -> Option<String> {
    let parent = path.parent()?;
    if parent.as_os_str().is_empty() {
        return None;
    }
    let parent = parent.to_string_lossy().replace('\\', "/");
    let parent = parent.trim_end_matches('/');
    let base = if parent.starts_with('/') {
        format!("file://{parent}")
    } else {
        format!("file:///{parent}")
    };
    Some(if base.ends_with('/') {
        base
    } else {
        format!("{base}/")
    })
}

fn text_line_at_offset(line_starts: &[f32], offset: f32) -> usize {
    if line_starts.is_empty() {
        return 0;
    }
    line_starts
        .partition_point(|start| *start <= offset + 0.5)
        .saturating_sub(1)
}

fn apply_text_search(viewer: &mut ViewerState, forward: bool, line_height: f32) {
    let query = viewer.search.query.clone();
    if query.is_empty() {
        viewer.search.text_matches.clear();
        viewer.search.text_query = query;
        viewer.search.text_current = None;
        viewer.search.status = Some("検索文字列を入力してください".to_owned());
        viewer.search.error = true;
        return;
    }
    let current_line = if viewer.wrap_text && !viewer.text_line_starts.is_empty() {
        text_line_at_offset(&viewer.text_line_starts, viewer.scroll_y)
    } else {
        (viewer.scroll_y / line_height).floor().max(0.0) as usize
    };
    if viewer.search.text_query != query {
        let matches = match &viewer.content {
            ViewerContent::Text(text) => find_text_matches(&text.text, &query),
            _ => Vec::new(),
        };
        viewer.search.text_query = query;
        viewer.search.text_matches = matches;
        viewer.search.text_current = None;
    }
    let len = viewer.search.text_matches.len();
    if len == 0 {
        viewer.search.text_current = None;
        viewer.search.status = Some("見つかりません".to_owned());
        viewer.search.error = true;
        return;
    }
    let index = if forward {
        match viewer.search.text_current {
            Some(index) if index < len => (index + 1) % len,
            _ => viewer
                .search
                .text_matches
                .iter()
                .position(|found| found.line >= current_line)
                .unwrap_or(0),
        }
    } else {
        match viewer.search.text_current {
            Some(index) if index < len => (index + len - 1) % len,
            _ => viewer
                .search
                .text_matches
                .iter()
                .rposition(|found| found.line < current_line)
                .unwrap_or(len - 1),
        }
    };
    viewer.search.text_current = Some(index);
    let line = viewer.search.text_matches[index].line;
    viewer.scroll_x = 0.0;
    viewer.scroll_y = if viewer.wrap_text && !viewer.text_line_starts.is_empty() {
        (viewer.text_line_starts.get(line).copied().unwrap_or(0.0) - line_height).max(0.0)
    } else {
        line.saturating_sub(1) as f32 * line_height
    };
    viewer.scroll_to_bottom = false;
    viewer.scroll_dirty = true;
    viewer.search.status = Some(format!("{} / {} 件", index + 1, len));
    viewer.search.error = false;
}

fn text_layout(
    text: &str,
    text_color: Color32,
    wrap_width: Option<f32>,
) -> Option<egui::text::LayoutJob> {
    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() {
        return None;
    }
    let text_format = egui::text::TextFormat {
        font_id: mono_font(12.5),
        color: text_color,
        ..Default::default()
    };
    let mut job = egui::text::LayoutJob::default();
    job.wrap.max_width = wrap_width.unwrap_or(f32::INFINITY);
    job.wrap.break_anywhere = wrap_width.is_some();
    for (index, line) in lines.iter().enumerate() {
        if index > 0 {
            job.append("\n", 0.0, text_format.clone());
        }
        job.append(line, 0.0, text_format.clone());
    }
    Some(job)
}

fn text_line_number_gutter_width(ctx: &egui::Context, line_count: usize) -> f32 {
    let digits = line_count.max(1).to_string().len();
    let sample = "0".repeat(digits);
    ctx.fonts_mut(|fonts| {
        fonts
            .layout_no_wrap(sample, mono_font(12.5), Color32::WHITE)
            .size()
            .x
    }) + TEXT_LINE_NUMBER_GAP
}

fn text_line_starts(galley: &egui::text::Galley) -> Vec<f32> {
    let mut starts = Vec::new();
    let mut starts_line = true;
    for row in &galley.rows {
        if starts_line {
            starts.push(row.pos.y);
        }
        starts_line = row.ends_with_newline;
    }
    starts
}

fn hex_dump_at(out: &mut String, bytes: &[u8], base: u64) {
    use std::fmt::Write as _;
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for (line, chunk) in bytes.chunks(16).enumerate() {
        let address = base.saturating_add((line as u64).saturating_mul(16));
        let _ = write!(out, "{address:08x}  ");
        for i in 0..16 {
            if let Some(byte) = chunk.get(i) {
                out.push(HEX[(byte >> 4) as usize] as char);
                out.push(HEX[(byte & 0x0f) as usize] as char);
            } else {
                out.push_str("  ");
            }
            out.push(' ');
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
}

fn sync_viewer_scroll<R>(
    viewer: &mut ViewerState,
    output: &egui::scroll_area::ScrollAreaOutput<R>,
    ctx: &egui::Context,
) {
    let offset = output.state.clamped_offset();
    viewer.max_scroll_x = (output.content_size.x - output.inner_rect.width()).max(0.0);
    viewer.max_scroll_y = (output.content_size.y - output.inner_rect.height()).max(0.0);
    viewer.scroll_x = offset.x;
    if viewer.scroll_to_bottom {
        let target = viewer.max_scroll_y;
        viewer.scroll_to_bottom = false;
        let changed = (target - viewer.scroll_y).abs() > 0.5;
        viewer.scroll_y = target;
        viewer.scroll_dirty = changed;
        if changed {
            ctx.request_repaint();
        }
    } else {
        viewer.scroll_y = offset.y;
        viewer.scroll_dirty = false;
    }
}

fn viewer_content_height(available_height: f32, fullscreen: bool) -> f32 {
    if fullscreen {
        available_height.max(100.0)
    } else {
        (available_height - 86.0).max(100.0)
    }
}

fn draw_video_transport(
    ui: &mut Ui,
    p: &Palette,
    rect: Rect,
    request_id: u64,
    video: &mut ViewerVideo,
    action: &mut Option<ModalAction>,
) {
    let inner = rect.shrink2(Vec2::new(2.0, 2.0));
    if inner.width() < 120.0 || inner.height() < 28.0 {
        return;
    }

    let button_top = inner.top();
    let button_h = 24.0;
    let font = body_font(11.0);
    let toggle_label = if video.finished {
        "最初から再生"
    } else if video.paused {
        "再生"
    } else {
        "一時停止"
    };
    let toggle_w = (text_width(ui, toggle_label, &font) + 22.0).max(62.0);
    let toggle_rect = Rect::from_min_size(
        Pos2::new(inner.left(), button_top),
        Vec2::new(toggle_w, button_h),
    );
    if rect_button(
        ui,
        Id::unique(("viewer-video-toggle", request_id)),
        toggle_rect,
        toggle_label,
        &font,
        BtnKind::Primary,
        false,
        true,
        p,
    )
    .clicked()
    {
        *action = Some(ModalAction::ToggleViewerVideoPause);
    }
    let mut x = toggle_rect.right() + 6.0;
    for (label, delta) in [
        ("5秒戻る", -VIDEO_SEEK_SMALL_SECS),
        ("5秒進む", VIDEO_SEEK_SMALL_SECS),
        ("30秒戻る", -VIDEO_SEEK_LARGE_SECS),
        ("30秒進む", VIDEO_SEEK_LARGE_SECS),
    ] {
        let width = text_width(ui, label, &font) + 16.0;
        let rect = Rect::from_min_size(Pos2::new(x, button_top), Vec2::new(width, button_h));
        if rect.right() > inner.right() {
            break;
        }
        if rect_button(
            ui,
            Id::unique(("viewer-video-step", request_id, delta)),
            rect,
            label,
            &font,
            BtnKind::Normal,
            false,
            true,
            p,
        )
        .clicked()
        {
            let target = video_seek_target(video.position, delta, video.info.duration);
            video.scrub = None;
            *action = Some(ModalAction::SeekViewerVideo(target));
        }
        x = rect.right() + 6.0;
    }

    let status_font = body_font(11.5);
    let status = video_status_label(
        video.position,
        video.info.duration,
        video.paused,
        video.finished,
        video.scrub,
    );
    let status_left = x + 4.0;
    let status_width = (inner.right() - status_left).max(0.0);
    if status_width > 20.0 {
        let shown = elide_start(ui, &status, &status_font, status_width);
        let color = if video.finished {
            p.text_muted
        } else if video.paused || video.scrub.is_some() {
            p.mark
        } else {
            p.accent
        };
        ui.painter().text(
            Pos2::new(inner.right(), button_top + button_h / 2.0),
            Align2::RIGHT_CENTER,
            shown,
            status_font,
            color,
        );
    }

    let center_y = inner.bottom() - 8.0;
    let track_rect = Rect::from_min_max(
        Pos2::new(inner.left(), center_y - 3.0),
        Pos2::new(inner.right(), center_y + 3.0),
    );
    let hit_rect = Rect::from_min_max(
        Pos2::new(inner.left(), center_y - 10.0),
        Pos2::new(inner.right(), center_y + 10.0),
    );
    let seekable = video.info.duration.filter(|duration| !duration.is_zero());
    let response = ui.interact(
        hit_rect,
        Id::unique(("viewer-video-progress", request_id)),
        if seekable.is_some() {
            Sense::click_and_drag()
        } else {
            Sense::hover()
        },
    );
    if let Some(duration) = seekable {
        if response.is_pointer_button_down_on() {
            if let Some(position) = response.interact_pointer_pos() {
                video.scrub = Some(video_scrub_position(position.x, track_rect, duration));
            }
        }
        if response.hovered() || response.is_pointer_button_down_on() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
    }
    let shown_position = video.scrub.unwrap_or(video.position);
    let fraction = video_progress_fraction(shown_position, seekable);
    let painter = ui.painter().with_clip_rect(hit_rect);
    painter.rect_filled(track_rect, 2.0, p.panel_header);
    let filled_w = track_rect.width() * fraction;
    if filled_w > 0.0 {
        let filled = Rect::from_min_size(track_rect.min, Vec2::new(filled_w, track_rect.height()));
        painter.rect_filled(
            filled,
            2.0,
            if seekable.is_some() {
                p.accent
            } else {
                p.text_dim
            },
        );
    }
    if seekable.is_some() {
        painter.circle_filled(
            Pos2::new(track_rect.left() + filled_w, center_y),
            4.5,
            if response.hovered() || response.is_pointer_button_down_on() {
                p.text
            } else {
                p.accent
            },
        );
        if response.drag_stopped() || response.clicked() {
            if let Some(target) = video.scrub.take() {
                *action = Some(ModalAction::SeekViewerVideo(target));
            }
        }
    }
}

fn draw_exif_panel(ui: &mut Ui, p: &Palette, exif: &ImageExif, max_height: f32) {
    Frame::new()
        .fill(p.panel_header)
        .stroke(Stroke::new(1.0, p.line_dim))
        .inner_margin(Margin {
            left: 12,
            right: 12,
            top: 7,
            bottom: 7,
        })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let title = if exif.fields.is_empty() {
                    "EXIF 情報".to_owned()
                } else {
                    format!("EXIF 情報（{} 項目）", exif.fields.len())
                };
                ui.label(RichText::new(title).font(body_font(11.5)).color(p.mark));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new("I / Esc で閉じる")
                            .font(body_font(10.0))
                            .color(p.text_dim),
                    );
                });
            });
            ui.add_space(4.0);
            ScrollArea::vertical()
                .id_salt("viewer-exif-scroll")
                .auto_shrink([false, true])
                .max_height(max_height)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    if let Some(err) = &exif.error {
                        ui.add(
                            egui::Label::new(
                                RichText::new(err).font(body_font(11.5)).color(p.danger),
                            )
                            .wrap(),
                        );
                    } else if exif.fields.is_empty() {
                        ui.label(
                            RichText::new("この画像には EXIF 情報がありません。")
                                .font(body_font(11.5))
                                .color(p.text_muted),
                        );
                    } else {
                        for field in &exif.fields {
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                ui.label(
                                    RichText::new(format!("{}:", field.label))
                                        .font(body_font(11.0))
                                        .color(p.text_muted),
                                );
                                ui.label(
                                    RichText::new(&field.value)
                                        .font(body_font(12.0))
                                        .color(p.text),
                                );
                            });
                            ui.add_space(2.0);
                        }
                    }
                });
        });
}

fn oriented_image_size(width: f32, height: f32, rotation: u8) -> Vec2 {
    if rotation.is_multiple_of(2) {
        Vec2::new(width, height)
    } else {
        Vec2::new(height, width)
    }
}

fn pdf_page_fits_view(viewer: &ViewerState, pdf: &PdfViewer) -> bool {
    let scale = if viewer.fit {
        viewer.fit_scale
    } else {
        viewer.zoom
    };
    if scale <= 0.0 {
        return false;
    }
    let size = oriented_image_size(pdf.width as f32, pdf.height as f32, viewer.image_rotation);
    size.x * scale <= viewer.view_width + 0.5 && size.y * scale <= viewer.view_height + 0.5
}

/// Source-image UV coordinates for the visual top-left, top-right,
/// bottom-right and bottom-left corners after clockwise quarter turns.
fn image_rotation_uvs(rotation: u8) -> [Pos2; 4] {
    let uv = |x: f32, y: f32| Pos2::new(x, y);
    match rotation % 4 {
        0 => [uv(0.0, 0.0), uv(1.0, 0.0), uv(1.0, 1.0), uv(0.0, 1.0)],
        1 => [uv(0.0, 1.0), uv(0.0, 0.0), uv(1.0, 0.0), uv(1.0, 1.0)],
        2 => [uv(1.0, 1.0), uv(0.0, 1.0), uv(0.0, 0.0), uv(1.0, 0.0)],
        _ => [uv(1.0, 0.0), uv(1.0, 1.0), uv(0.0, 1.0), uv(0.0, 0.0)],
    }
}

fn draw_rotated_texture(
    painter: &egui::Painter,
    texture_id: egui::TextureId,
    rect: Rect,
    rotation: u8,
) {
    let rotation = rotation % 4;
    if rotation == 0 {
        painter.image(
            texture_id,
            rect,
            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
            Color32::WHITE,
        );
        return;
    }
    let corners = [
        rect.left_top(),
        rect.right_top(),
        rect.right_bottom(),
        rect.left_bottom(),
    ];
    let mut mesh = egui::Mesh::with_texture(texture_id);
    for (pos, uv) in corners.into_iter().zip(image_rotation_uvs(rotation)) {
        mesh.vertices.push(egui::epaint::Vertex {
            pos,
            uv,
            color: Color32::WHITE,
        });
    }
    mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
    painter.add(egui::Shape::mesh(mesh));
}

fn pdf_bounds_to_display_rect(
    draw_rect: Rect,
    bounds: [f32; 4],
    page_width: f32,
    page_height: f32,
    rotation: u8,
) -> Option<Rect> {
    if page_width <= 0.0
        || page_height <= 0.0
        || draw_rect.width() <= 0.0
        || draw_rect.height() <= 0.0
    {
        return None;
    }
    let x0 = (bounds[0] / page_width).clamp(0.0, 1.0);
    let y0 = (bounds[1] / page_height).clamp(0.0, 1.0);
    let x1 = (bounds[2] / page_width).clamp(0.0, 1.0);
    let y1 = (bounds[3] / page_height).clamp(0.0, 1.0);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let rotate = |x: f32, y: f32| match rotation % 4 {
        0 => (x, y),
        1 => (1.0 - y, x),
        2 => (1.0 - x, 1.0 - y),
        _ => (y, 1.0 - x),
    };
    let corners = [
        rotate(x0, y0),
        rotate(x1, y0),
        rotate(x1, y1),
        rotate(x0, y1),
    ];
    let min_x = corners
        .iter()
        .map(|(x, _)| *x)
        .fold(f32::INFINITY, f32::min);
    let max_x = corners
        .iter()
        .map(|(x, _)| *x)
        .fold(f32::NEG_INFINITY, f32::max);
    let min_y = corners
        .iter()
        .map(|(_, y)| *y)
        .fold(f32::INFINITY, f32::min);
    let max_y = corners
        .iter()
        .map(|(_, y)| *y)
        .fold(f32::NEG_INFINITY, f32::max);
    Some(Rect::from_min_max(
        Pos2::new(
            draw_rect.left() + min_x * draw_rect.width(),
            draw_rect.top() + min_y * draw_rect.height(),
        ),
        Pos2::new(
            draw_rect.left() + max_x * draw_rect.width(),
            draw_rect.top() + max_y * draw_rect.height(),
        ),
    ))
}

fn draw_pdf_search_highlights(
    painter: &egui::Painter,
    draw_rect: Rect,
    rotation: u8,
    page_index: usize,
    text_page: &fs::PdfTextPage,
    matches: &[PdfSearchMatch],
    current: Option<usize>,
) {
    for (index, found) in matches.iter().enumerate() {
        if found.page_index != page_index {
            continue;
        }
        let is_current = current == Some(index);
        let fill = if is_current {
            Color32::from_rgba_unmultiplied(255, 142, 0, 120)
        } else {
            Color32::from_rgba_unmultiplied(255, 218, 0, 65)
        };
        for bounds in &found.boxes {
            let Some(rect) = pdf_bounds_to_display_rect(
                draw_rect,
                *bounds,
                text_page.width,
                text_page.height,
                rotation,
            ) else {
                continue;
            };
            painter.rect_filled(rect, 1.0, fill);
            if is_current {
                painter.rect_stroke(
                    rect,
                    1.0,
                    egui::Stroke::new(1.2, Color32::from_rgba_unmultiplied(255, 112, 0, 235)),
                    egui::StrokeKind::Inside,
                );
            }
        }
    }
}

fn draw_viewer(
    ui: &mut Ui,
    p: &Palette,
    viewer: &mut ViewerState,
    action: &mut Option<ModalAction>,
    fullscreen: bool,
) {
    let markdown_preview = viewer.markdown_preview_active();
    let meta = match &viewer.content {
        ViewerContent::Loading | ViewerContent::Failed(_) => String::new(),
        ViewerContent::Text(text) => {
            let mut meta = format!("{} ・ {}", text.encoding, format_size(text.size));
            if text.truncated {
                meta.push_str(" ・ 先頭 512 KiB のみ表示");
            }
            if text.replaced {
                meta.push_str(" ・ 置換文字あり");
            }
            if viewer.markdown_preview_active() {
                meta.push_str(" ・ Markdown プレビュー");
            } else if viewer.wrap_text {
                meta.push_str(" ・ 折り返し");
            }
            meta
        }
        ViewerContent::Binary(binary) => {
            let mut meta = format!(
                "バイナリ ・ {} ・ 0x{:08x} から",
                format_size(binary.size),
                binary.offset
            );
            if binary.loading {
                meta.push_str(" ・ 読み込み中…");
            }
            if let Some(err) = &binary.error {
                meta.push_str(&format!(" ・ {err}"));
            }
            meta
        }
        ViewerContent::Image(image) => {
            let mut meta = format!(
                "{} ・ {} × {} ・ {}",
                image.format,
                image.width,
                image.height,
                format_size(image.file_size)
            );
            if !viewer.image_rotation.is_multiple_of(4) {
                meta.push_str(&format!(
                    " ・ 回転 {}°",
                    (viewer.image_rotation % 4) as u16 * 90
                ));
            }
            meta
        }
        ViewerContent::Pdf(pdf) => {
            let mut meta = format!(
                "PDF ・ {}/{} ページ ・ {} × {} ・ {}",
                pdf.page_index + 1,
                pdf.page_count,
                pdf.width,
                pdf.height,
                format_size(pdf.file_size)
            );
            if pdf.pending.is_some() {
                meta.push_str(" ・ 読み込み中…");
            }
            if let Some(err) = &pdf.error {
                meta.push_str(&format!(" ・ {err}"));
            }
            if !viewer.image_rotation.is_multiple_of(4) {
                meta.push_str(&format!(
                    " ・ 回転 {}°",
                    (viewer.image_rotation % 4) as u16 * 90
                ));
            }
            meta
        }
        ViewerContent::Video(video) => {
            let mut meta = format!(
                "{} ・ {} × {} ・ {}",
                video.info.format,
                video.info.width,
                video.info.height,
                video
                    .info
                    .duration
                    .map(format_playback_elapsed)
                    .unwrap_or_else(|| "長さ不明".to_owned())
            );
            if !viewer.image_rotation.is_multiple_of(4) {
                meta.push_str(&format!(
                    " ・ 回転 {}°",
                    (viewer.image_rotation % 4) as u16 * 90
                ));
            }
            meta
        }
    };
    if !fullscreen {
        if !meta.is_empty() {
            ui.label(
                RichText::new(meta)
                    .font(body_font(11.0))
                    .color(p.text_muted),
            );
            ui.add_space(2.0);
        }
        let display_path = viewer.source_path.as_deref().unwrap_or(&viewer.path);
        ui.label(
            RichText::new(archive::display_location(display_path))
                .font(mono_font(10.5))
                .color(p.text_dim),
        );
        ui.add_space(6.0);
    }
    if viewer.search.open {
        let focus = viewer.search.focus;
        viewer.search.focus = false;
        let status = viewer.search.status.clone();
        let status_error = viewer.search.error;
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("検索")
                    .font(body_font(11.0))
                    .color(p.text_muted),
            );
            let mut output = TextEdit::singleline(&mut viewer.search.query)
                .id(Id::unique("viewer-search-input"))
                .font(body_font(12.5))
                .desired_width(300.0)
                .margin(Margin::symmetric(8, 5))
                .hint_text("検索文字列")
                .show(ui);
            if focus {
                focus_text_edit(&mut output, ui, true);
            }
            if let Some(status) = status {
                ui.add(
                    egui::Label::new(
                        RichText::new(status.as_str())
                            .font(body_font(11.0))
                            .color(if status_error { p.danger } else { p.text_muted }),
                    )
                    .truncate(),
                )
                .on_hover_text(status);
            }
        });
        let query_changed = match &viewer.content {
            ViewerContent::Text(_) => viewer.search.text_query != viewer.search.query,
            ViewerContent::Binary(_) => viewer.search.binary_query != viewer.search.query,
            ViewerContent::Pdf(_) => viewer.search.pdf_query != viewer.search.query,
            _ => false,
        };
        if query_changed {
            if !matches!(viewer.content, ViewerContent::Pdf(_)) || !viewer.search.searching {
                viewer.search.status = None;
                viewer.search.error = false;
            }
            match &viewer.content {
                ViewerContent::Text(_) => {
                    viewer.search.text_matches.clear();
                    viewer.search.text_current = None;
                }
                ViewerContent::Binary(_) => {
                    viewer.search.binary_last_match = None;
                    if viewer.search.searching {
                        viewer.search.seq = viewer.search.seq.wrapping_add(1);
                        viewer.search.searching = false;
                    }
                }
                ViewerContent::Pdf(_) => {
                    viewer.search.pdf_matches.clear();
                    viewer.search.pdf_current = None;
                }
                _ => {}
            }
        }
        ui.add_space(2.0);
    }
    if viewer.exif_open {
        if let ViewerContent::Image(image) = &viewer.content {
            let max_height = (ui.available_height() * 0.35).clamp(88.0, 200.0);
            draw_exif_panel(ui, p, &image.exif, max_height);
            ui.add_space(6.0);
        }
    }
    if !fullscreen {
        ui.add_space(6.0);
    }

    // Leave room for the hint line and button row below the content, plus
    // the video transport strip when not fullscreen.
    let video_content = matches!(viewer.content, ViewerContent::Video(_));
    let mut view_h = viewer_content_height(ui.available_height(), fullscreen);
    if video_content && !fullscreen {
        view_h = (view_h - VIDEO_TRANSPORT_H - 6.0).max(100.0);
    }
    viewer.view_height = view_h;

    Frame::new()
        .fill(p.bg_deep)
        .stroke(if fullscreen {
            Stroke::NONE
        } else {
            Stroke::new(1.0, p.line_dim)
        })
        .inner_margin(if fullscreen {
            Margin::same(0)
        } else {
            Margin::same(8)
        })
        .show(ui, |ui| {
            let avail_w = ui.available_width();
            let (content_rect, _) =
                ui.allocate_exact_size(Vec2::new(avail_w, view_h), Sense::hover());
            viewer.view_width = content_rect.width();
            let mut child = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(content_rect)
                    .layout(Layout::top_down(Align::Min)),
            );
            child.set_clip_rect(content_rect);
            match &mut viewer.content {
                ViewerContent::Loading => {
                    child.vertical_centered(|ui| {
                        ui.add_space((view_h / 2.0 - 12.0).max(8.0));
                        ui.label(
                            RichText::new("読み込み中…")
                                .font(display_font(11.0))
                                .color(p.accent),
                        );
                    });
                }
                ViewerContent::Failed(message) => {
                    child.vertical_centered(|ui| {
                        ui.add_space((view_h / 2.0 - 34.0).max(8.0));
                        ui.label(
                            RichText::new("閲覧できません")
                                .font(body_font(15.0))
                                .color(p.danger),
                        );
                        ui.add_space(6.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(message.as_str())
                                    .font(body_font(12.0))
                                    .color(p.text_muted),
                            )
                            .wrap(),
                        );
                    });
                }
                ViewerContent::Text(text) => {
                    let empty = text.text.is_empty();
                    if markdown_preview {
                        let cache = viewer.markdown_cache.clone();
                        let image_base = markdown_image_base_uri(&viewer.path);
                        let mut scroll = ScrollArea::vertical()
                            .id_salt("viewer-text-scroll")
                            .auto_shrink([false, false])
                            .max_height(view_h);
                        if viewer.scroll_dirty {
                            scroll = scroll.vertical_scroll_offset(viewer.scroll_y);
                        }
                        let output = scroll.show(&mut child, |ui| {
                            Frame::new()
                                .inner_margin(Margin::symmetric(16, 12))
                                .show(ui, |ui| {
                                    ui.set_min_width(ui.available_width());
                                    if empty {
                                        ui.label(
                                            RichText::new("（空のファイル）")
                                                .font(body_font(12.0))
                                                .color(p.text_muted),
                                        );
                                    } else {
                                        let mut cache = cache.borrow_mut();
                                        let mut markdown_viewer =
                                            egui_commonmark::CommonMarkViewer::new()
                                                .indentation_spaces(2)
                                                .table_column_spacing(10.0);
                                        if let Some(base) = &image_base {
                                            markdown_viewer = markdown_viewer
                                                .default_implicit_uri_scheme(base.as_str());
                                        }
                                        markdown_viewer.show(ui, &mut cache, &text.text);
                                    }
                                });
                        });
                        sync_viewer_scroll(viewer, &output, ui.ctx());
                        return;
                    }
                    let line_count = text.text.lines().count();
                    let gutter_width = text_line_number_gutter_width(child.ctx(), line_count);
                    let wrap_width = viewer
                        .wrap_text
                        .then(|| (content_rect.width() - gutter_width - 16.0).max(40.0));
                    let width_matches = match (viewer.text_job_width, wrap_width) {
                        (None, None) => true,
                        (Some(previous), Some(current)) => (previous - current).abs() < 0.5,
                        _ => false,
                    };
                    if !empty && (viewer.text_galley.is_none() || !width_matches) {
                        viewer.text_galley = text_layout(&text.text, p.text, wrap_width)
                            .map(|job| child.ctx().fonts_mut(|fonts| fonts.layout_job(job)));
                        viewer.text_job_width = wrap_width;
                        viewer.text_line_starts = viewer
                            .text_galley
                            .as_ref()
                            .map(|galley| text_line_starts(galley))
                            .unwrap_or_default();
                        viewer.scroll_dirty = true;
                    }
                    let galley = viewer.text_galley.clone();
                    let line_starts = &viewer.text_line_starts;
                    let mut scroll = if viewer.wrap_text {
                        ScrollArea::vertical()
                    } else {
                        ScrollArea::both()
                    }
                    .id_salt("viewer-text-scroll")
                    .auto_shrink([false, false])
                    .max_height(view_h);
                    let dirty = viewer.scroll_dirty;
                    if dirty {
                        scroll = scroll
                            .horizontal_scroll_offset(viewer.scroll_x)
                            .vertical_scroll_offset(viewer.scroll_y);
                    }
                    let output = scroll.show(&mut child, |ui| {
                        if empty {
                            ui.label(
                                RichText::new("（空のファイル）")
                                    .font(body_font(12.0))
                                    .color(p.text_muted),
                            );
                        } else if let Some(galley) = galley {
                            ui.horizontal_top(|ui| {
                                ui.spacing_mut().item_spacing.x = 0.0;
                                let (numbers_rect, _) = ui.allocate_exact_size(
                                    Vec2::new(gutter_width, galley.size().y),
                                    Sense::hover(),
                                );
                                let clip = ui.clip_rect();
                                let first = line_starts.partition_point(|top| {
                                    numbers_rect.top() + *top < clip.top() - 24.0
                                });
                                let end = line_starts.partition_point(|top| {
                                    numbers_rect.top() + *top <= clip.bottom()
                                });
                                let number_font = mono_font(12.5);
                                let painter = ui.painter();
                                for (index, top) in
                                    line_starts.iter().enumerate().take(end).skip(first)
                                {
                                    painter.text(
                                        Pos2::new(
                                            numbers_rect.right() - TEXT_LINE_NUMBER_GAP,
                                            numbers_rect.top() + *top,
                                        ),
                                        Align2::RIGHT_TOP,
                                        (index + 1).to_string(),
                                        number_font.clone(),
                                        p.accent,
                                    );
                                }
                                ui.add(egui::Label::new(galley).extend());
                            });
                        }
                    });
                    sync_viewer_scroll(viewer, &output, ui.ctx());
                }
                ViewerContent::Binary(binary) => {
                    let lines = binary_visible_lines(view_h);
                    let needed = binary_needed_bytes(binary.offset, lines, binary.size);
                    let can_load =
                        binary.error.is_none() && !binary.loading && !binary.covers(needed);
                    if let Some(bytes) = binary.visible_bytes(lines) {
                        let mut body = String::with_capacity(bytes.len() / 16 * 80 + 128);
                        hex_dump_at(&mut body, bytes, binary.offset);
                        child.add(
                            egui::Label::new(
                                RichText::new(body).font(mono_font(12.0)).color(p.text),
                            )
                            .extend(),
                        );
                    } else {
                        child.vertical_centered(|ui| {
                            ui.add_space((view_h / 2.0 - 12.0).max(8.0));
                            if let Some(err) = &binary.error {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(err.as_str())
                                            .font(body_font(11.0))
                                            .color(p.danger),
                                    )
                                    .wrap(),
                                );
                            } else {
                                ui.label(
                                    RichText::new("読み込み中…")
                                        .font(display_font(11.0))
                                        .color(p.accent),
                                );
                            }
                        });
                    }
                    if can_load {
                        *action = Some(ModalAction::LoadViewerMore);
                    }
                }
                ViewerContent::Image(image) => {
                    let rotation = viewer.image_rotation % 4;
                    let oriented =
                        oriented_image_size(image.width as f32, image.height as f32, rotation);
                    if viewer.fit {
                        let scale = (content_rect.width() / oriented.x)
                            .min(content_rect.height() / oriented.y)
                            .max(0.01);
                        viewer.fit_scale = scale;
                        let target =
                            Rect::from_center_size(content_rect.center(), oriented * scale);
                        draw_rotated_texture(child.painter(), image.texture.id(), target, rotation);
                        viewer.scroll_dirty = false;
                    } else {
                        let size = oriented * viewer.zoom;
                        let texture_id = image.texture.id();
                        let mut scroll = ScrollArea::both()
                            .id_salt("viewer-image-pan")
                            .auto_shrink([false, false])
                            .max_height(view_h);
                        if viewer.scroll_dirty {
                            scroll = scroll
                                .horizontal_scroll_offset(viewer.scroll_x)
                                .vertical_scroll_offset(viewer.scroll_y);
                        }
                        let output = scroll.show(&mut child, |ui| {
                            let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
                            draw_rotated_texture(ui.painter(), texture_id, rect, rotation);
                        });
                        sync_viewer_scroll(viewer, &output, ui.ctx());
                    }
                }
                ViewerContent::Pdf(pdf) => {
                    let rotation = viewer.image_rotation % 4;
                    let oriented =
                        oriented_image_size(pdf.width as f32, pdf.height as f32, rotation);
                    let text_page = pdf
                        .search_text
                        .as_ref()
                        .and_then(|pages| pages.get(pdf.page_index));
                    let search_matches = &viewer.search.pdf_matches;
                    let search_current = viewer.search.pdf_current;
                    let page_index = pdf.page_index;
                    if viewer.fit {
                        let scale = (content_rect.width() / oriented.x)
                            .min(content_rect.height() / oriented.y)
                            .max(0.01);
                        viewer.fit_scale = scale;
                        let target =
                            Rect::from_center_size(content_rect.center(), oriented * scale);
                        draw_rotated_texture(child.painter(), pdf.texture.id(), target, rotation);
                        if let Some(text_page) = text_page {
                            draw_pdf_search_highlights(
                                child.painter(),
                                target,
                                rotation,
                                page_index,
                                text_page,
                                search_matches,
                                search_current,
                            );
                        }
                        viewer.scroll_dirty = false;
                    } else {
                        let size = oriented * viewer.zoom;
                        let texture_id = pdf.texture.id();
                        let mut scroll = ScrollArea::both()
                            .id_salt("viewer-image-pan")
                            .auto_shrink([false, false])
                            .max_height(view_h);
                        if viewer.scroll_dirty {
                            scroll = scroll
                                .horizontal_scroll_offset(viewer.scroll_x)
                                .vertical_scroll_offset(viewer.scroll_y);
                        }
                        let output = scroll.show(&mut child, |ui| {
                            let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
                            draw_rotated_texture(ui.painter(), texture_id, rect, rotation);
                            if let Some(text_page) = text_page {
                                draw_pdf_search_highlights(
                                    ui.painter(),
                                    rect,
                                    rotation,
                                    page_index,
                                    text_page,
                                    search_matches,
                                    search_current,
                                );
                            }
                        });
                        sync_viewer_scroll(viewer, &output, ui.ctx());
                    }
                }
                ViewerContent::Video(video) => {
                    if let Some(texture) = &video.texture {
                        let rotation = viewer.image_rotation % 4;
                        let frame_w = crate::video::FRAME_WIDTH as f32;
                        let frame_h = crate::video::FRAME_HEIGHT as f32;
                        let oriented = oriented_image_size(frame_w, frame_h, rotation);
                        let scale = (content_rect.width() / oriented.x)
                            .min(content_rect.height() / oriented.y)
                            .max(0.01);
                        let target =
                            Rect::from_center_size(content_rect.center(), oriented * scale);
                        draw_rotated_texture(child.painter(), texture.id(), target, rotation);
                    } else {
                        child.vertical_centered(|ui| {
                            ui.add_space((view_h / 2.0 - 24.0).max(8.0));
                            let message = if video.finished {
                                "再生できる映像がありません"
                            } else {
                                "動画を読み込み中…"
                            };
                            ui.label(RichText::new(message).font(display_font(11.0)).color(
                                if video.finished {
                                    p.text_muted
                                } else {
                                    p.accent
                                },
                            ));
                        });
                    }
                }
            }
        });

    if fullscreen {
        return;
    }

    if let ViewerContent::Video(video) = &mut viewer.content {
        ui.add_space(6.0);
        let (transport_rect, _) = ui.allocate_exact_size(
            Vec2::new(ui.available_width(), VIDEO_TRANSPORT_H),
            Sense::hover(),
        );
        draw_video_transport(ui, p, transport_rect, viewer.request_id, video, action);
    }

    let image_mode = matches!(
        viewer.content,
        ViewerContent::Image(_) | ViewerContent::Pdf(_)
    );
    let hint = if viewer.search.open {
        "検索: Enter 次へ ・ Shift+Enter 前へ ・ Esc で検索を閉じる".to_owned()
    } else {
        match &viewer.content {
            ViewerContent::Loading | ViewerContent::Failed(_) => {
                "F: 全画面 ・ Enter / V / Q / Esc: 閉じる".to_owned()
            }
            ViewerContent::Text(_) if viewer.markdown_preview_active() => {
                "P: ソース表示 ・ F: 全画面 ・ HJKL / 矢印: スクロール ・ PgUp/PgDn ・ Home/End ・ Enter / V / Q / Esc: 閉じる".to_owned()
            }
            ViewerContent::Text(_) if is_markdown_name(&viewer.name) => format!(
                "P: Markdown プレビュー ・ W: 折り返し {} ・ /: 検索 ・ F: 全画面 ・ HJKL / 矢印: スクロール ・ PgUp/PgDn ・ Home/End ・ Enter / V / Q / Esc: 閉じる",
                if viewer.wrap_text { "ON" } else { "OFF" }
            ),
            ViewerContent::Text(_) => format!(
                "W: 折り返し {} ・ /: 検索 ・ F: 全画面 ・ HJKL / 矢印: スクロール ・ PgUp/PgDn ・ Home/End ・ Enter / V / Q / Esc: 閉じる",
                if viewer.wrap_text { "ON" } else { "OFF" }
            ),
            ViewerContent::Binary(_) => {
                "/: 検索 ・ F: 全画面 ・ ↑↓ / J K: 1 行 ・ PgUp/PgDn ・ Home/End ・ Enter / V / Q / Esc: 閉じる".to_owned()
            }
            ViewerContent::Image(_) => {
                "↑↓: 前後の画像 ・ HJKL / ←→: 移動 ・ +/-: ズーム ・ R / Shift+R: 回転 ・ [ ]: Fit / 100% ・ I: EXIF ・ F: 全画面 ・ Enter / V / Q / Esc: 閉じる".to_owned()
            }
            ViewerContent::Pdf(_) => {
                "/: 検索 ・ PgUp/PgDn: 前 / 次のページ（画面内に収まっているときは ↑↓ も） ・ Home/End ・ G / Shift+G: 最初 / 最後 ・ HJKL / ←→: 移動 ・ +/-: ズーム ・ R / Shift+R: 回転 ・ [ ]: Fit / 100% ・ F: 全画面 ・ Enter / V / Q / Esc: 閉じる".to_owned()
            }
            ViewerContent::Video(video) => {
                let toggle = if video.finished {
                    "Space: 最初から再生"
                } else {
                    "Space: 再生 / 一時停止"
                };
                format!(
                    "{toggle} ・ ← / →: 5秒シーク ・ Shift+← / →: 30秒 ・ R / Shift+R: 回転 ・ F: 全画面 ・ Enter / V / Q / Esc: 閉じる"
                )
            }
        }
    };
    ui.add_space(8.0);
    if image_mode {
        ui.label(
            RichText::new(format!("{} ・ {}", viewer.zoom_label(), hint))
                .font(body_font(10.5))
                .color(p.text_muted),
        );
    } else {
        ui.label(
            RichText::new(hint)
                .font(body_font(10.5))
                .color(p.text_muted),
        );
    }
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if dialog_button(ui, "閉じる", BtnKind::Normal, p) {
                *action = Some(ModalAction::Close);
            }
            if viewer.markdown_preview_available() {
                let btn_font = body_font(11.5);
                if button(
                    ui,
                    "プレビュー",
                    &btn_font,
                    BtnKind::Normal,
                    viewer.markdown_preview,
                    true,
                    28.0,
                    8.0,
                    76.0,
                    p,
                )
                .on_hover_text("Markdown プレビューを切り替える (P)")
                .clicked()
                {
                    viewer.toggle_markdown_preview();
                }
            }
            if image_mode {
                let btn_font = body_font(11.5);
                if matches!(viewer.content, ViewerContent::Image(_))
                    && button(
                        ui,
                        "EXIF",
                        &btn_font,
                        BtnKind::Normal,
                        viewer.exif_open,
                        true,
                        28.0,
                        8.0,
                        56.0,
                        p,
                    )
                    .on_hover_text("EXIF 情報を表示 / 非表示 (I)")
                    .clicked()
                {
                    viewer.exif_open = !viewer.exif_open;
                }
                if button(
                    ui,
                    "回転",
                    &btn_font,
                    BtnKind::Normal,
                    !viewer.image_rotation.is_multiple_of(4),
                    true,
                    28.0,
                    8.0,
                    56.0,
                    p,
                )
                .on_hover_text("右に 90° 回転 (R) ・ Shift+R で左に 90°")
                .clicked()
                {
                    viewer.rotate_image(true);
                }
                if button(
                    ui,
                    "100%",
                    &btn_font,
                    BtnKind::Normal,
                    !viewer.fit && (viewer.zoom - 1.0).abs() < 0.001,
                    true,
                    28.0,
                    8.0,
                    48.0,
                    p,
                )
                .clicked()
                {
                    viewer.set_actual();
                }
                if button(
                    ui,
                    "Fit",
                    &btn_font,
                    BtnKind::Normal,
                    viewer.fit,
                    true,
                    28.0,
                    8.0,
                    44.0,
                    p,
                )
                .clicked()
                {
                    viewer.set_fit();
                }
                if button(
                    ui,
                    "+",
                    &btn_font,
                    BtnKind::Normal,
                    false,
                    true,
                    28.0,
                    8.0,
                    32.0,
                    p,
                )
                .clicked()
                {
                    viewer.zoom_in();
                }
                if button(
                    ui,
                    "-",
                    &btn_font,
                    BtnKind::Normal,
                    false,
                    true,
                    28.0,
                    8.0,
                    32.0,
                    p,
                )
                .clicked()
                {
                    viewer.zoom_out();
                }
            }
        });
    });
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
    direct: bool,
    max_h: f32,
    action: &mut Option<ModalAction>,
) {
    ui.label(
        RichText::new(if direct {
            format!("{} 件の項目を完全に削除します。", paths.len())
        } else {
            format!("{} 件の項目を OS のゴミ箱へ移動します。", paths.len())
        })
        .font(body_font(13.5))
        .color(p.text),
    );
    ui.add_space(4.0);
    ui.label(
        RichText::new(if direct {
            "ゴミ箱には入りません。元に戻せません。"
        } else {
            "完全削除ではありません。Finder / エクスプローラー / デスクトップ環境のゴミ箱から戻せます。"
        })
        .font(body_font(11.0))
        .color(if direct { p.danger } else { p.text_muted }),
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
        RichText::new(if direct {
            "Y: 完全に削除 ・ Esc: キャンセル"
        } else {
            "Y: ゴミ箱へ移動 ・ Esc: キャンセル"
        })
        .font(body_font(10.5))
        .color(p.text_dim),
    );
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if dialog_button(
                ui,
                if direct {
                    "完全に削除 (Y)"
                } else {
                    "ゴミ箱へ (Y)"
                },
                BtnKind::Danger,
                p,
            ) {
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

fn draw_command_input(
    ui: &mut Ui,
    p: &Palette,
    state: &mut CommandInputState,
    action: &mut Option<ModalAction>,
) {
    ui.label(
        RichText::new(format!(
            "対象: {}{}",
            state.target_name,
            if state.target_is_dir {
                "（フォルダ）"
            } else {
                ""
            }
        ))
        .font(body_font(12.5))
        .color(p.text),
    );
    ui.add_space(2.0);
    ui.label(
        RichText::new(state.target.to_string_lossy())
            .font(mono_font(10.5))
            .color(p.text_muted),
    );
    ui.label(
        RichText::new(format!("作業フォルダ: {}", state.cwd.display()))
            .font(body_font(11.0))
            .color(p.text_muted),
    );
    ui.add_space(8.0);
    let focus = state.focus;
    state.focus = false;
    let mut output = TextEdit::singleline(&mut state.command)
        .id(Id::unique("modal-command-input"))
        .font(mono_font(13.0))
        .desired_width(f32::INFINITY)
        .margin(Margin::symmetric(10, 9))
        .hint_text("例: file %n ・ ffprobe %f")
        .show(ui);
    if focus {
        focus_text_edit(&mut output, ui, true);
    }
    if let Some(err) = state.error.as_deref() {
        ui.add_space(6.0);
        ui.label(RichText::new(err).font(body_font(12.0)).color(p.danger));
    }
    let mut append_target = state.append_target;
    if ui
        .checkbox(
            &mut append_target,
            RichText::new("対象を末尾に追加（%f / %n がない場合）").font(body_font(11.0)),
        )
        .changed()
    {
        state.append_target = append_target;
        // Clicking the checkbox moves keyboard focus away from the command
        // field; put it back so typing can continue immediately.
        output.response.request_focus();
    }
    ui.label(
        RichText::new("Tab で追加するかを切り替え ・ %f = 対象のフルパス ・ %n = 対象の名前")
            .font(body_font(11.0))
            .color(p.text_muted),
    );
    ui.label(
        RichText::new("プレースホルダはシェル用にクォートされて置換されます。")
            .font(body_font(11.0))
            .color(p.text_muted),
    );
    ui.label(
        RichText::new("現在のフォルダで実行し、標準出力・標準エラーを表示します（標準入力なし）。")
            .font(body_font(11.0))
            .color(p.text_muted),
    );
    ui.label(
        RichText::new("対話が必要なコマンドは、Shift+X で開くシェルを使ってください。")
            .font(body_font(11.0))
            .color(p.text_muted),
    );
    ui.add_space(14.0);
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if dialog_button(ui, "実行", BtnKind::Primary, p) {
                *action = Some(ModalAction::SubmitCommand);
            }
            if dialog_button(ui, "キャンセル", BtnKind::Normal, p) {
                *action = Some(ModalAction::Close);
            }
        });
    });
}

fn draw_command_output(
    ui: &mut Ui,
    p: &Palette,
    state: &mut CommandOutputState,
    max_content_h: f32,
    cancel_requested: bool,
    action: &mut Option<ModalAction>,
) {
    ui.label(
        RichText::new(format!("作業フォルダ: {}", state.cwd.display()))
            .font(body_font(11.0))
            .color(p.text_muted),
    );
    ui.add_space(4.0);
    Frame::new()
        .fill(p.bg_deep)
        .stroke(Stroke::new(1.0, p.line_dim))
        .inner_margin(Margin::symmetric(8, 6))
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(
                    RichText::new(&state.command)
                        .font(mono_font(11.0))
                        .color(p.text),
                )
                .wrap()
                .selectable(true),
            );
        });
    ui.add_space(8.0);
    if state.running {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(
                RichText::new(if cancel_requested {
                    "中止しています…"
                } else {
                    "実行中…"
                })
                .font(body_font(12.0))
                .color(p.text_muted),
            );
        });
        ui.add_space(6.0);
        ui.label(
            RichText::new("標準出力・標準エラーを取得しています。Esc でも中止できます。")
                .font(body_font(11.0))
                .color(p.text_muted),
        );
        ui.add_space(14.0);
        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if !cancel_requested && dialog_button(ui, "中止", BtnKind::Normal, p) {
                    *action = Some(ModalAction::CancelCommand);
                }
            });
        });
        return;
    }
    let status_color = if state.success {
        p.accent
    } else if state.cancelled {
        p.text_muted
    } else {
        p.danger
    };
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(&state.status)
                .font(body_font(12.5))
                .color(status_color),
        );
        if state.truncated {
            ui.label(
                RichText::new(format!(
                    "・出力が大きいため先頭 {} のみ表示",
                    format_size(shell::OUTPUT_LIMIT as u64)
                ))
                .font(body_font(11.0))
                .color(p.text_muted),
            );
        }
    });
    ui.add_space(6.0);
    let output_h = (max_content_h - 200.0).max(120.0);
    let mut scroll = ScrollArea::vertical()
        .id_salt("modal-command-output")
        .max_height(output_h)
        .auto_shrink([false, false]);
    if state.scroll_dirty {
        scroll = scroll.vertical_scroll_offset(state.scroll_y);
    }
    let empty = state.output.is_empty();
    let output = scroll.show(ui, |ui| {
        ui.set_width(ui.available_width());
        let text = if empty {
            "（出力はありません）"
        } else {
            state.output.as_str()
        };
        ui.add(
            egui::Label::new(RichText::new(text).font(mono_font(11.5)).color(if empty {
                p.text_muted
            } else {
                p.text
            }))
            .wrap()
            .selectable(true),
        );
    });
    state.max_scroll_y = (output.content_size.y - output.inner_rect.height()).max(0.0);
    state.scroll_y = output.state.clamped_offset().y;
    state.scroll_dirty = false;
    ui.add_space(10.0);
    ui.label(
        RichText::new("↑↓ / PgUp/PgDn / Home/End: スクロール ・ Esc / Enter: 閉じる")
            .font(body_font(11.0))
            .color(p.text_muted),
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

#[allow(clippy::too_many_arguments)]
fn draw_plugins(
    ui: &mut Ui,
    p: &Palette,
    store: &plugin::PluginStore,
    audio_playing: Option<&(String, String, bool)>,
    loop_one: bool,
    audio_backends: &str,
    max_content_h: f32,
    action: &mut Option<ModalAction>,
) {
    ui.label(
        RichText::new("外部プラグインは plugins フォルダの *.json で定義します。")
            .font(body_font(11.0))
            .color(p.text_muted),
    );
    if let Some(dir) = &store.dir {
        ui.add(
            egui::Label::new(
                RichText::new(dir.to_string_lossy())
                    .font(mono_font(10.5))
                    .color(p.text_dim),
            )
            .wrap(),
        );
    } else {
        ui.label(
            RichText::new("プラグインフォルダを特定できません")
                .font(body_font(11.0))
                .color(p.danger),
        );
    }
    ui.label(
        RichText::new(format!(
            "オーディオの利用可能なバックエンド: {audio_backends}"
        ))
        .font(body_font(11.0))
        .color(p.text_muted),
    );
    if let Some((name, player, paused)) = audio_playing {
        let paused = *paused;
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!(
                    "{}: {name}（{player}）",
                    if paused {
                        "♪ 一時停止中"
                    } else {
                        "♪ 再生中"
                    }
                ))
                .font(body_font(12.0))
                .color(if paused { p.mark } else { p.accent }),
            );
        });
    }
    ui.add_space(6.0);
    let list_h = (max_content_h - 270.0).max(100.0);
    let scroll = ScrollArea::vertical()
        .id_salt("modal-plugins-list")
        .max_height(list_h)
        .auto_shrink([false, false]);
    scroll.show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(
            RichText::new(format!(
                "読み込み済み: 外部 {} 件 ・ 同じ拡張子は一覧の上にあるプラグインが優先",
                store
                    .plugins
                    .iter()
                    .filter(|plugin| !plugin.builtin)
                    .count()
            ))
            .font(body_font(11.0))
            .color(p.text_muted),
        );
        for plugin in &store.plugins {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(&plugin.name)
                        .font(body_font(12.5))
                        .color(p.text),
                );
                if plugin.builtin {
                    ui.label(RichText::new("内蔵").font(body_font(10.0)).color(p.info));
                }
                ui.label(
                    RichText::new(format!("[{}]", plugin.id))
                        .font(mono_font(10.0))
                        .color(p.text_dim),
                );
            });
            ui.add(
                egui::Label::new(
                    RichText::new(format!("拡張子: {}", plugin.extensions.join(", ")))
                        .font(mono_font(10.5))
                        .color(p.text_muted),
                )
                .wrap(),
            );
            if let Some(description) = &plugin.description {
                ui.add(
                    egui::Label::new(
                        RichText::new(description)
                            .font(body_font(11.0))
                            .color(p.text_muted),
                    )
                    .wrap(),
                );
            }
            match &plugin.action {
                PluginAction::Audio => {
                    ui.label(
                        RichText::new(
                            "内蔵プレーヤー（ffplay / openmpt123 / afplay / mpv / VLC・OS 既定）",
                        )
                        .font(body_font(10.5))
                        .color(p.text_dim),
                    );
                }
                PluginAction::Command(command) => {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("コマンド: {}", command.join(" ")))
                                .font(mono_font(10.5))
                                .color(p.text_dim),
                        )
                        .wrap(),
                    );
                }
            }
        }
        if !store.errors.is_empty() {
            ui.add_space(10.0);
            ui.label(
                RichText::new("読み込みエラー")
                    .font(body_font(12.0))
                    .color(p.danger),
            );
            for error in &store.errors {
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("・{error}"))
                            .font(body_font(11.0))
                            .color(p.danger),
                    )
                    .wrap(),
                );
            }
        }
    });
    ui.add_space(10.0);
    let hint = if audio_playing.is_some() {
        "R: 再読み込み ・ L: 1曲ループ ・ Space: 一時停止 / 再開 ・ H: 再生中の曲へ ・ S: 停止 ・ Enter / Esc: 閉じる"
    } else {
        "R: 再読み込み ・ L: 1曲ループ ・ Enter / Esc: 閉じる"
    };
    ui.label(
        RichText::new(hint)
            .font(body_font(11.0))
            .color(p.text_muted),
    );
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if dialog_button(ui, "閉じる", BtnKind::Normal, p) {
                *action = Some(ModalAction::Close);
            }
            if dialog_button(ui, "再読み込み", BtnKind::Normal, p) {
                *action = Some(ModalAction::ReloadPlugins);
            }
            if dialog_button(ui, "フォルダを開く", BtnKind::Normal, p) {
                *action = Some(ModalAction::OpenPluginsFolder);
            }
        });
    });
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if dialog_button(
                ui,
                if loop_one {
                    "1曲ループ: ON"
                } else {
                    "1曲ループ: OFF"
                },
                BtnKind::Normal,
                p,
            ) {
                *action = Some(ModalAction::ToggleAudioLoop);
            }
            if audio_playing.is_some()
                && dialog_button(
                    ui,
                    if audio_playing.is_some_and(|(_, _, paused)| *paused) {
                        "再開"
                    } else {
                        "一時停止"
                    },
                    BtnKind::Primary,
                    p,
                )
            {
                *action = Some(ModalAction::ToggleAudioPause);
            }
            if audio_playing.is_some() && dialog_button(ui, "停止", BtnKind::Normal, p) {
                *action = Some(ModalAction::StopAudio);
            }
            if audio_playing.is_some() && dialog_button(ui, "再生中の曲へ", BtnKind::Normal, p)
            {
                *action = Some(ModalAction::GotoPlayingTrack);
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
    fn fnbar_keeps_all_hints_in_one_row_and_compacts_for_small_windows() {
        let ctx = egui::Context::default();
        theme::install_fonts(&ctx);
        let mut widths = None;
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            widths = Some((fnbar_width(ui, false), fnbar_width(ui, true)));
        });
        output.drop_without_applying_deltas();
        let (normal, compact) = widths.unwrap();
        assert!(normal <= 1200.0, "default-width row overflowed: {normal}");
        assert!(
            normal > 940.0,
            "test must exercise the compact layout: {normal}"
        );
        assert!(compact <= 940.0, "minimum-width row overflowed: {compact}");
    }

    #[test]
    fn key_hint_setting_hides_the_entire_bottom_strip() {
        assert!(fnbar_visible(false, true));
        assert!(!fnbar_visible(false, false));
        assert!(!fnbar_visible(true, true));
    }

    #[test]
    fn fnbar_prefers_normal_keys_and_leaves_redundant_f_keys_free() {
        let display_keys: Vec<&str> = FunctionKey::ALL.iter().map(|(_, key, _)| *key).collect();
        assert_eq!(
            display_keys,
            ["?", "R", "F3", "F4", "C", "M", "K", "D", "F9", "Q"]
        );
    }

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
    fn persisted_history_is_deduplicated_and_capped() {
        let values = vec![
            "/a".to_owned(),
            String::new(),
            "/b".to_owned(),
            "/a".to_owned(),
        ];
        assert_eq!(
            history_from_config(&values),
            vec![PathBuf::from("/a"), PathBuf::from("/b")]
        );
        let many: Vec<String> = (0..300).map(|index| format!("/dir{index}")).collect();
        let loaded = history_from_config(&many);
        assert_eq!(loaded.len(), HISTORY_LIMIT);
        assert_eq!(loaded.last(), Some(&PathBuf::from("/dir255")));
        assert_eq!(
            paths_from_config(&["/x".to_owned(), String::new(), "/y".to_owned()]),
            vec![PathBuf::from("/x"), PathBuf::from("/y")]
        );
    }

    #[test]
    fn playback_position_shows_total_and_percent_when_known() {
        assert_eq!(
            format_playback_position(Duration::from_secs(0), Some(Duration::from_secs(100))),
            "00:00 / 01:40 ( 0%)"
        );
        assert_eq!(
            format_playback_position(Duration::from_secs(5), Some(Duration::from_secs(100))),
            "00:05 / 01:40 ( 5%)"
        );
        assert_eq!(
            format_playback_position(Duration::from_secs(30), Some(Duration::from_secs(120))),
            "00:30 / 02:00 (25%)"
        );
        assert_eq!(
            format_playback_position(Duration::from_secs(125), Some(Duration::from_secs(100))),
            "02:05 / 01:40 (100%)"
        );
        assert_eq!(
            format_playback_position(Duration::from_secs(30), None),
            "00:30"
        );
        assert_eq!(
            format_playback_position(Duration::from_secs(30), Some(Duration::ZERO)),
            "00:30"
        );
        assert_eq!(
            format_playback_position(Duration::from_millis(1_500), Some(Duration::from_secs(2))),
            "00:01 / 00:02 (75%)"
        );
    }

    #[test]
    fn video_transport_status_reports_playing_paused_finished_and_scrubbing() {
        let total = Some(Duration::from_secs(100));
        assert_eq!(
            video_status_label(Duration::from_secs(5), total, false, false, None),
            "再生中 00:05 / 01:40 ( 5%)"
        );
        assert_eq!(
            video_status_label(Duration::from_secs(30), total, true, false, None),
            "一時停止中 00:30 / 01:40 (30%)"
        );
        assert_eq!(
            video_status_label(Duration::from_secs(125), total, false, true, None),
            "再生終了 01:40 / 01:40 (100%)"
        );
        assert_eq!(
            video_status_label(
                Duration::from_secs(5),
                total,
                false,
                false,
                Some(Duration::from_secs(30))
            ),
            "シーク 00:30 / 01:40 (30%)"
        );
        assert_eq!(
            video_status_label(Duration::from_secs(7), None, false, true, None),
            "再生終了 00:07"
        );
    }

    #[test]
    fn video_transport_progress_and_seek_targets_are_clamped() {
        let duration = Some(Duration::from_secs(100));
        assert_eq!(video_progress_fraction(Duration::ZERO, duration), 0.0);
        assert_eq!(
            video_progress_fraction(Duration::from_secs(25), duration),
            0.25
        );
        assert_eq!(
            video_progress_fraction(Duration::from_secs(120), duration),
            1.0
        );
        assert_eq!(video_progress_fraction(Duration::from_secs(5), None), 0.0);
        assert_eq!(
            video_progress_fraction(Duration::from_secs(5), Some(Duration::ZERO)),
            0.0
        );

        let position = Duration::from_secs(7);
        assert_eq!(
            video_seek_target(position, 5, duration),
            Duration::from_secs(12)
        );
        assert_eq!(video_seek_target(position, -30, duration), Duration::ZERO);
        assert_eq!(
            video_seek_target(Duration::from_secs(95), 30, duration),
            Duration::from_secs(100)
        );
        assert_eq!(
            video_seek_target(position, 30, None),
            Duration::from_secs(37)
        );

        let track = Rect::from_min_max(Pos2::new(10.0, 0.0), Pos2::new(110.0, 10.0));
        let total = Duration::from_secs(100);
        assert_eq!(video_scrub_position(10.0, track, total), Duration::ZERO);
        assert_eq!(
            video_scrub_position(35.0, track, total),
            Duration::from_secs(25)
        );
        assert_eq!(
            video_scrub_position(200.0, track, total),
            Duration::from_secs(100)
        );
        assert_eq!(video_scrub_position(0.0, track, total), Duration::ZERO);
    }

    #[test]
    fn video_transport_buttons_and_seekbar_handle_pointer_input() {
        fn test_video() -> ViewerVideo {
            ViewerVideo {
                info: crate::video::VideoInfo {
                    width: 1280,
                    height: 720,
                    duration: Some(Duration::from_secs(100)),
                    has_audio: true,
                    format: "MP4".to_owned(),
                    size: 0,
                },
                texture: None,
                position: Duration::from_secs(10),
                paused: false,
                finished: false,
                scrub: None,
            }
        }

        fn frame(
            ctx: &egui::Context,
            video: &mut ViewerVideo,
            action: &mut Option<ModalAction>,
            time: f64,
            events: Vec<egui::Event>,
        ) {
            let p = Palette::new(ThemeName::Mint);
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 100.0))),
                time: Some(time),
                events,
                ..Default::default()
            };
            ctx.run_ui(raw, |ui| {
                draw_video_transport(
                    ui,
                    &p,
                    Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 58.0)),
                    7,
                    video,
                    action,
                );
            })
            .drop_without_applying_deltas();
        }

        fn button(pos: Pos2, pressed: bool) -> egui::Event {
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            }
        }

        let ctx = egui::Context::default();
        let mut video = test_video();
        let mut action = None;
        let toggle = Pos2::new(20.0, 14.0);
        // Hover for a frame first so egui's hit-test has the widget rect.
        frame(
            &ctx,
            &mut video,
            &mut action,
            0.0,
            vec![egui::Event::PointerMoved(toggle)],
        );
        frame(
            &ctx,
            &mut video,
            &mut action,
            0.1,
            vec![egui::Event::PointerMoved(toggle), button(toggle, true)],
        );
        assert!(action.is_none());
        frame(
            &ctx,
            &mut video,
            &mut action,
            0.2,
            vec![egui::Event::PointerMoved(toggle), button(toggle, false)],
        );
        assert!(matches!(action, Some(ModalAction::ToggleViewerVideoPause)));

        // A click halfway along the track seeks to the midpoint.
        let ctx = egui::Context::default();
        let mut video = test_video();
        let mut action = None;
        let half = Pos2::new(400.0, 48.0);
        frame(
            &ctx,
            &mut video,
            &mut action,
            0.0,
            vec![egui::Event::PointerMoved(half)],
        );
        frame(
            &ctx,
            &mut video,
            &mut action,
            0.1,
            vec![egui::Event::PointerMoved(half), button(half, true)],
        );
        assert!(video.scrub.is_some());
        assert!(action.is_none());
        frame(
            &ctx,
            &mut video,
            &mut action,
            0.2,
            vec![egui::Event::PointerMoved(half), button(half, false)],
        );
        assert!(
            matches!(action, Some(ModalAction::SeekViewerVideo(target)) if target.abs_diff(Duration::from_secs(50)) < Duration::from_millis(1))
        );

        // Dragging from 75% to 25% previews while held, then seeks on release.
        let ctx = egui::Context::default();
        let mut video = test_video();
        let mut action = None;
        let start = Pos2::new(599.0, 48.0);
        let end = Pos2::new(201.0, 48.0);
        frame(
            &ctx,
            &mut video,
            &mut action,
            0.0,
            vec![egui::Event::PointerMoved(start)],
        );
        frame(
            &ctx,
            &mut video,
            &mut action,
            0.1,
            vec![egui::Event::PointerMoved(start), button(start, true)],
        );
        assert_eq!(video.scrub, Some(Duration::from_secs(75)));
        frame(
            &ctx,
            &mut video,
            &mut action,
            0.2,
            vec![egui::Event::PointerMoved(end)],
        );
        assert_eq!(video.scrub, Some(Duration::from_secs(25)));
        assert!(action.is_none());
        frame(
            &ctx,
            &mut video,
            &mut action,
            0.3,
            vec![egui::Event::PointerMoved(end), button(end, false)],
        );
        assert!(video.scrub.is_none());
        assert!(
            matches!(action, Some(ModalAction::SeekViewerVideo(target)) if target.abs_diff(Duration::from_secs(25)) < Duration::from_millis(1))
        );
    }

    #[test]
    fn remote_audio_plugin_matches_the_decoded_file_name_extension() {
        let store = plugin::PluginStore::load_from(None);
        let remote =
            remote::encode(&remote::parse_target("alice@example.com:/srv/song.mp3").unwrap());
        // The encoded remote path has no useful extension of its own.
        assert!(store.find_for_path(&remote).is_none());
        assert!(has_audio_plugin(&store, &remote, "song.mp3"));
        assert!(!has_audio_plugin(&store, &remote, "song.txt"));
        assert!(has_audio_plugin(
            &store,
            Path::new("/tmp/song.dsf"),
            "song.dsf"
        ));
        assert_eq!(audio_source_name(&remote), "song.mp3");
        assert!(audio_queue_entry_exists(&remote));
    }

    #[test]
    fn remote_audio_queue_is_built_from_decoded_names() {
        let store = plugin::PluginStore::load_from(None);
        let first =
            remote::encode(&remote::parse_target("alice@example.com:/srv/first.mp3").unwrap());
        let second =
            remote::encode(&remote::parse_target("alice@example.com:/srv/second.dsf").unwrap());
        let notes =
            remote::encode(&remote::parse_target("alice@example.com:/srv/notes.txt").unwrap());
        let rows = vec![
            test_entry("first.mp3", EntryKind::File, first.to_str().unwrap()),
            test_entry("notes.txt", EntryKind::File, notes.to_str().unwrap()),
            test_entry("second.dsf", EntryKind::File, second.to_str().unwrap()),
        ];
        let (queue, queue_index) = build_audio_queue(&store, &rows, &second);
        assert_eq!(queue, [first, second.clone()]);
        assert_eq!(queue_index, 1);
    }

    #[test]
    fn audio_display_title_prefers_artist_when_available() {
        assert_eq!(audio_display_title("Song", "Artist"), "Artist - Song");
        assert_eq!(audio_display_title("Song", ""), "Song");
        assert_eq!(audio_display_title("Song", "  "), "Song");
    }

    #[test]
    fn audio_position_advances_by_segment_and_freezes_while_paused() {
        let base = Duration::from_secs(3);
        assert_eq!(
            audio_playback_position(base, Duration::from_millis(1500), None),
            Duration::from_millis(4500)
        );
        assert_eq!(
            audio_playback_position(
                Duration::from_secs(5),
                Duration::from_secs(99),
                Some(Duration::from_secs(5))
            ),
            Duration::from_secs(5)
        );
        assert_eq!(
            audio_playback_position(
                Duration::from_millis(4500),
                Duration::from_millis(500),
                Some(Duration::from_millis(4500))
            ),
            Duration::from_millis(4500)
        );
    }

    #[test]
    fn playing_track_marker_uses_the_queue_source_and_draws_in_pane_views() {
        fn collect_texts(shape: &egui::epaint::Shape, texts: &mut Vec<String>) {
            match shape {
                egui::epaint::Shape::Text(text) => texts.push(text.galley.text().to_owned()),
                egui::epaint::Shape::Vec(shapes) => {
                    for shape in shapes {
                        collect_texts(shape, texts);
                    }
                }
                _ => {}
            }
        }

        fn render(remote: &Path, playing_path: Option<&Path>, thumbnail: bool) -> Vec<String> {
            let ctx = egui::Context::default();
            theme::install_fonts(&ctx);
            let p = Palette::new(ThemeName::Mint);
            let entry = test_entry(
                "song.mp3",
                EntryKind::File,
                remote.to_str().expect("test remote path is UTF-8"),
            );
            let mut pane = Pane::new(remote.to_path_buf(), SortSpec::default());
            pane.rows = vec![entry];
            pane.loaded = true;
            pane.cursor = 0;
            let thumbnails: HashMap<PathBuf, ThumbnailCacheEntry> = HashMap::new();
            let mut thumbnail_state = ThumbnailDrawState {
                cache: &thumbnails,
                requests: Vec::new(),
                columns: 1,
            };
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 700.0))),
                ..Default::default()
            };
            let output = ctx.run_ui(raw, |ui| {
                let rect = ui.available_rect_before_wrap();
                if thumbnail {
                    draw_pane(
                        ui,
                        rect,
                        &mut pane,
                        Side::Left,
                        false,
                        &p,
                        1.0,
                        false,
                        playing_path,
                        Some(&mut thumbnail_state),
                    );
                } else {
                    draw_pane(
                        ui,
                        rect,
                        &mut pane,
                        Side::Left,
                        false,
                        &p,
                        1.0,
                        false,
                        playing_path,
                        None,
                    );
                }
            });
            let mut texts = Vec::new();
            for clipped in &output.shapes {
                collect_texts(&clipped.shape, &mut texts);
            }
            output.drop_without_applying_deltas();
            texts
        }

        let remote =
            remote::encode(&remote::parse_target("alice@example.com:/srv/song.mp3").unwrap());
        let cache = PathBuf::from("/tmp/spearmint-audio/item.mp3");
        let playback = AudioPlayback {
            id: 7,
            title: "Song".to_owned(),
            artist: String::new(),
            duration: Some(Duration::from_secs(100)),
            path: cache.clone(),
            queue: vec![remote.clone()],
            queue_index: 0,
            player: "ffplay".to_owned(),
            started: Instant::now(),
            position_base: Duration::ZERO,
            paused_at: None,
            cancel: Arc::new(AtomicBool::new(false)),
            fade_out: None,
            handle: None,
        };
        assert_eq!(
            playback.source_path(),
            remote.as_path(),
            "remote audio should match the remote pane entry, not its local download"
        );
        let fallback = AudioPlayback {
            queue: Vec::new(),
            ..playback
        };
        assert_eq!(fallback.source_path(), cache.as_path());

        for thumbnail in [false, true] {
            let playing = render(&remote, Some(remote.as_path()), thumbnail);
            assert!(
                playing.iter().any(|text| text == "♪ song.mp3"),
                "thumbnail={thumbnail}: {playing:?}"
            );
            let other_path = render(&remote, Some(cache.as_path()), thumbnail);
            assert!(other_path.iter().any(|text| text == "song.mp3"));
            assert!(!other_path.iter().any(|text| text.contains('♪')));
            let no_audio = render(&remote, None, thumbnail);
            assert!(!no_audio.iter().any(|text| text.contains('♪')));
        }
    }

    #[test]
    fn playback_elapsed_is_formatted() {
        assert_eq!(format_playback_elapsed(Duration::from_secs(0)), "00:00");
        assert_eq!(format_playback_elapsed(Duration::from_secs(65)), "01:05");
        assert_eq!(
            format_playback_elapsed(Duration::from_secs(3661)),
            "1:01:01"
        );
    }

    #[test]
    fn file_mask_parses_patterns_and_clear_values() {
        assert!(file_mask_from_input("").unwrap().is_all());
        assert!(file_mask_from_input("  *  ").unwrap().is_all());
        assert!(file_mask_from_input("*.*").unwrap().is_all());
        assert!(file_mask_from_input("*.pdf, *").unwrap().is_all());
        assert!(file_mask_from_input(",").is_err());
        let mask = file_mask_from_input("*.PDF, README*").unwrap();
        assert!(mask.matches("report.pdf"));
        assert!(mask.matches("README.md"));
        assert!(!mask.matches("notes.txt"));
        assert_eq!(mask.raw, "*.PDF, README*");
    }

    #[test]
    fn file_mask_hides_files_but_keeps_folders_and_parent() {
        let mut pane = Pane::new(PathBuf::from("/tmp/root"), SortSpec::default());
        pane.parent = Some(PathBuf::from("/tmp"));
        pane.entries = vec![
            test_entry("docs", EntryKind::Directory, "/tmp/root/docs"),
            test_entry("notes.txt", EntryKind::File, "/tmp/root/notes.txt"),
            test_entry("report.pdf", EntryKind::File, "/tmp/root/report.pdf"),
        ];
        pane.mask = file_mask_from_input("*.pdf").unwrap();
        let rows = pane.visible_rows(true);
        let names: Vec<&str> = rows.iter().map(|entry| entry.name.as_str()).collect();
        assert!(names.contains(&".."));
        assert!(names.contains(&"docs"));
        assert!(names.contains(&"report.pdf"));
        assert!(!names.contains(&"notes.txt"));
    }

    #[test]
    fn name_filter_narrows_rows_preserves_marks_and_selects_first_match() {
        let mut pane = Pane::new(PathBuf::from("/tmp/root"), SortSpec::default());
        pane.parent = Some(PathBuf::from("/tmp"));
        pane.entries = vec![
            test_entry("docs", EntryKind::Directory, "/tmp/root/docs"),
            test_entry("Notes.txt", EntryKind::File, "/tmp/root/Notes.txt"),
            test_entry(
                "Report Final.pdf",
                EntryKind::File,
                "/tmp/root/Report Final.pdf",
            ),
        ];
        pane.rows = pane.visible_rows(true);
        let notes = pane
            .rows
            .iter()
            .position(|entry| entry.name == "Notes.txt")
            .unwrap();
        pane.cursor = notes;
        let report_path = PathBuf::from("/tmp/root/Report Final.pdf");
        pane.marked.insert(report_path.clone());

        pane.name_filter = "REPORT".to_owned();
        pane.apply_name_filter(true);
        let names: Vec<&str> = pane.rows.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, vec!["..", "Report Final.pdf"]);
        assert_eq!(
            pane.current().map(|entry| entry.name.as_str()),
            Some("Report Final.pdf")
        );
        assert!(pane.marked.contains(&report_path));

        pane.name_filter = "docs".to_owned();
        pane.apply_name_filter(true);
        let names: Vec<&str> = pane.rows.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, vec!["..", "docs"]);
        assert_eq!(
            pane.current().map(|entry| entry.name.as_str()),
            Some("docs")
        );
        assert!(pane.marked.contains(&report_path));
        assert_eq!(pane.marked_count(), 0);

        pane.name_filter.clear();
        pane.apply_name_filter(true);
        assert_eq!(pane.marked_count(), 1);
        assert_eq!(pane.rows.len(), 4);
    }

    #[test]
    fn patterns_are_split_and_trimmed() {
        assert_eq!(
            parse_patterns(" *.png, *.jpg ; 2026* "),
            vec!["*.png", "*.jpg", "2026*"]
        );
        assert!(parse_patterns(" , ; ").is_empty());
    }

    fn test_entry(name: &str, kind: EntryKind, path: &str) -> Entry {
        Entry {
            name: name.to_owned(),
            sort_key: name.to_owned(),
            path: PathBuf::from(path),
            kind,
            link_is_dir: false,
            size: None,
            modified: None,
            hidden: false,
            parent_link: false,
        }
    }

    #[test]
    fn afx_mark_inversion_toggles_files_and_optional_dirs() {
        let mut pane = Pane::new(PathBuf::from("/tmp"), SortSpec::default());
        let file = test_entry("a.txt", EntryKind::File, "/tmp/a.txt");
        let dir = test_entry("sub", EntryKind::Directory, "/tmp/sub");
        pane.rows = vec![Entry::parent_row(Path::new("/")), dir.clone(), file.clone()];

        pane.invert_marks(false);
        assert!(pane.marked.contains(&file.path));
        assert!(!pane.marked.contains(&dir.path));

        pane.invert_marks(true);
        assert!(!pane.marked.contains(&file.path));
        assert!(pane.marked.contains(&dir.path));
    }

    #[test]
    fn marked_size_sums_visible_marked_files_and_skips_directories() {
        let mut pane = Pane::new(PathBuf::from("/tmp"), SortSpec::default());
        let mut first = test_entry("first.bin", EntryKind::File, "/tmp/first.bin");
        first.size = Some(1_500);
        let mut second = test_entry("second.bin", EntryKind::File, "/tmp/second.bin");
        second.size = Some(2_048);
        let mut unmarked = test_entry("unmarked.bin", EntryKind::File, "/tmp/unmarked.bin");
        unmarked.size = Some(9_999);
        let directory = test_entry("folder", EntryKind::Directory, "/tmp/folder");
        pane.rows = vec![
            Entry::parent_row(Path::new("/")),
            directory.clone(),
            first.clone(),
            second.clone(),
            unmarked,
        ];
        pane.marked.insert(directory.path.clone());
        pane.marked.insert(first.path.clone());
        pane.marked.insert(second.path.clone());
        pane.marked.insert(PathBuf::from("/tmp/not-visible.bin"));

        assert_eq!(pane.marked_count(), 3);
        assert_eq!(pane.marked_size(), 3_548);

        pane.marked.remove(&first.path);
        assert_eq!(pane.marked_count(), 2);
        assert_eq!(pane.marked_size(), 2_048);

        pane.marked.remove(&second.path);
        assert_eq!(pane.marked_count(), 1);
        assert_eq!(pane.marked_size(), 0);

        pane.rows[2].size = Some(u64::MAX);
        pane.rows[3].size = Some(10);
        pane.marked.insert(first.path);
        pane.marked.insert(second.path);
        assert_eq!(pane.marked_size(), u64::MAX);
    }

    #[test]
    fn pane_history_is_most_recent_first_and_deduplicated() {
        let mut pane = Pane::new(PathBuf::from("/a"), SortSpec::default());
        pane.note_visit(Path::new("/a"));
        pane.note_visit(Path::new("/b"));
        pane.note_visit(Path::new("/a"));
        let history: Vec<_> = pane
            .history
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
        assert_eq!(history, ["/a", "/b"]);
    }

    #[test]
    fn pane_history_remembers_256_entries() {
        let mut pane = Pane::new(PathBuf::from("/start"), SortSpec::default());
        for index in 0..300 {
            pane.note_visit(Path::new(&format!("/dir{index}")));
        }
        assert_eq!(pane.history.len(), HISTORY_LIMIT);
        assert_eq!(pane.history.first(), Some(&PathBuf::from("/dir299")));
        assert_eq!(pane.history.last(), Some(&PathBuf::from("/dir44")));
        pane.note_visit(Path::new("/dir100"));
        assert_eq!(pane.history.len(), HISTORY_LIMIT);
        assert_eq!(pane.history.first(), Some(&PathBuf::from("/dir100")));
    }

    #[test]
    fn history_filter_matches_label_and_path_case_insensitively() {
        let entry = |label: &str, hint: &str| MenuEntry {
            label: label.to_owned(),
            hint: hint.to_owned(),
            target: MenuTarget::Location(PathBuf::from(hint)),
        };
        let entries = vec![
            entry("Projects", "/Users/me/Projects"),
            entry("Spearmint", "/Users/me/github/spearmint"),
            entry("写真", "/Users/me/Pictures/2026"),
            entry("Archive", "/Volumes/Backup/old"),
        ];
        let labels = |query: &str| -> Vec<String> {
            filter_history_entries(&entries, query)
                .into_iter()
                .map(|entry| entry.label)
                .collect()
        };
        assert_eq!(labels("PROJECTS"), ["Projects"]);
        assert_eq!(labels("git"), ["Spearmint"]);
        assert_eq!(labels("2026"), ["写真"]);
        assert_eq!(labels("backup"), ["Archive"]);
        assert!(labels("missing").is_empty());
        assert_eq!(labels("").len(), entries.len());
    }

    #[test]
    fn history_scroll_target_keeps_keyboard_selection_visible() {
        // Jumping to the last filtered entry scrolls to its bottom.
        assert_eq!(
            menu_scroll_target_y(254, 0.0, 489.4, false, true),
            Some(254.0 * MENU_ROW_H + MENU_ROW_H - 489.4)
        );
        // Going back to the first entry scrolls to the top.
        assert_eq!(
            menu_scroll_target_y(0, 10_730.6, 489.4, false, true),
            Some(0.0)
        );
        // A selection already within the viewport leaves the offset alone.
        assert_eq!(menu_scroll_target_y(5, 0.0, 440.0, false, true), None);
        assert_eq!(
            menu_scroll_target_y(10, 0.0, 440.0, false, true),
            Some(44.0)
        );
        // Filter changes reset to the top; wheel scrolling alone does not
        // force a new offset.
        assert_eq!(
            menu_scroll_target_y(5, 100.0, 440.0, true, false),
            Some(0.0)
        );
        assert_eq!(menu_scroll_target_y(5, 100.0, 440.0, false, false), None);
    }

    #[test]
    fn horizontal_arrows_move_panes_then_go_up_at_the_outer_edge() {
        assert_eq!(
            horizontal_arrow_policy(Side::Left, Side::Right),
            HorizontalArrow::SwitchTo(Side::Right)
        );
        assert_eq!(
            horizontal_arrow_policy(Side::Right, Side::Left),
            HorizontalArrow::SwitchTo(Side::Left)
        );
        assert_eq!(
            horizontal_arrow_policy(Side::Left, Side::Left),
            HorizontalArrow::Parent
        );
        assert_eq!(
            horizontal_arrow_policy(Side::Right, Side::Right),
            HorizontalArrow::Parent
        );
    }

    #[test]
    fn windows_drive_cycling_wraps_and_matches_drive_roots() {
        let drives: Vec<PathBuf> = ["C:\\", "D:\\", "E:\\"]
            .into_iter()
            .map(PathBuf::from)
            .collect();
        assert_eq!(
            adjacent_windows_drive(&drives, Some(b'C'), true),
            Some(PathBuf::from("D:\\"))
        );
        assert_eq!(
            adjacent_windows_drive(&drives, Some(b'D'), true),
            Some(PathBuf::from("E:\\"))
        );
        assert_eq!(
            adjacent_windows_drive(&drives, Some(b'E'), true),
            Some(PathBuf::from("C:\\"))
        );
        assert_eq!(
            adjacent_windows_drive(&drives, Some(b'C'), false),
            Some(PathBuf::from("E:\\"))
        );
        assert_eq!(
            adjacent_windows_drive(&drives, None, true),
            Some(PathBuf::from("C:\\"))
        );
        assert_eq!(
            adjacent_windows_drive(&drives, None, false),
            Some(PathBuf::from("E:\\"))
        );
        assert_eq!(
            adjacent_windows_drive(&drives, Some(b'Z'), true),
            Some(PathBuf::from("C:\\"))
        );
        assert_eq!(adjacent_windows_drive(&[], None, true), None);

        assert_eq!(
            windows_drive_letter(Path::new("D:\\work\\song.mp3")),
            Some(b'D')
        );
        assert_eq!(windows_drive_letter(Path::new("d:/work")), Some(b'D'));
        assert_eq!(windows_drive_letter(Path::new(r"\\?\D:\work")), Some(b'D'));
        assert_eq!(
            windows_drive_letter(Path::new("\\\\server\\share\\song.mp3")),
            None
        );
        assert_eq!(windows_drive_root_letter(Path::new("D:\\")), Some(b'D'));
        assert_eq!(windows_drive_root_letter(Path::new("D:/")), Some(b'D'));
        assert_eq!(windows_drive_root_letter(Path::new(r"\\?\D:\")), Some(b'D'));
        assert_eq!(windows_drive_root_letter(Path::new("D:\\work")), None);
    }

    #[test]
    fn windows_drive_menu_letters_select_only_drive_entries() {
        let entries = vec![
            MenuEntry {
                label: "ホーム".to_owned(),
                hint: "C:\\Users\\alice".to_owned(),
                target: MenuTarget::Location(PathBuf::from("C:\\Users\\alice")),
            },
            MenuEntry {
                label: "ドライブ C:".to_owned(),
                hint: "C:\\".to_owned(),
                target: MenuTarget::Location(PathBuf::from("C:\\")),
            },
            MenuEntry {
                label: "ドライブ D:".to_owned(),
                hint: "D:\\".to_owned(),
                target: MenuTarget::Location(PathBuf::from("D:\\")),
            },
            MenuEntry {
                label: "保存した接続先".to_owned(),
                hint: "alice@example.com:/srv".to_owned(),
                target: MenuTarget::SavedRemote("alice@example.com:/srv".to_owned()),
            },
        ];
        assert_eq!(windows_drive_menu_index(&entries, b'C'), Some(1));
        assert_eq!(windows_drive_menu_index(&entries, b'd'), Some(2));
        assert_eq!(windows_drive_menu_index(&entries, b'E'), None);
        assert_eq!(windows_drive_menu_index(&entries, b'A'), None);
        assert_eq!(WINDOWS_DRIVE_KEYS.len(), 26);
        assert_eq!(WINDOWS_DRIVE_KEYS[0].1, b'A');
        assert_eq!(WINDOWS_DRIVE_KEYS[25].1, b'Z');
    }

    #[test]
    fn shift_o_mirrors_the_active_path_into_the_opposite_pane() {
        let left = Path::new("/tmp/left");
        let right = Path::new("/tmp/right");
        assert_eq!(
            mirror_pane_target(Side::Left, left),
            (Side::Right, left.to_path_buf())
        );
        assert_eq!(
            mirror_pane_target(Side::Right, right),
            (Side::Left, right.to_path_buf())
        );
        let virtual_path = Path::new("/tmp/pack.zip#inner/sub");
        assert_eq!(
            mirror_pane_target(Side::Left, virtual_path),
            (Side::Right, virtual_path.to_path_buf())
        );
    }

    #[test]
    fn thumbnail_grid_columns_and_cell_width_fill_the_single_pane() {
        let width = 1180.0;
        let columns = thumbnail_columns_for_width(width);
        let card_width = thumbnail_cell_width(width, columns);
        assert_eq!(columns, 6);
        let used = THUMB_GRID_PAD * 2.0
            + THUMB_SCROLLBAR_SPACE
            + columns as f32 * card_width
            + (columns - 1) as f32 * THUMB_GRID_GAP;
        assert!((used - width).abs() < 0.01);
        assert_eq!(thumbnail_columns_for_width(900.0), 5);
        assert_eq!(thumbnail_columns_for_width(300.0), 1);
    }

    #[test]
    fn filer_font_size_scales_rows_and_thumbnail_cells() {
        assert_eq!(filer_row_height(1.0), ROW_H);
        assert_eq!(thumbnail_cell_height(1.0), THUMB_CELL_H);
        assert!(filer_row_height(1.15) > ROW_H);
        assert!(thumbnail_cell_height(1.3) > THUMB_CELL_H);

        let normal = column_geom(0.0, 600.0, 1.0);
        let large = column_geom(0.0, 600.0, 1.3);
        assert!(large.name_right < normal.name_right);
        assert!(large.date_left < normal.date_left);
        assert!(column_geom(0.0, 500.0, 1.0).show_date);
        assert!(!column_geom(0.0, 500.0, 1.3).show_date);
    }

    #[test]
    fn settings_font_size_chip_emits_its_action() {
        fn text_rect(shape: &egui::epaint::Shape, label: &str) -> Option<Rect> {
            match shape {
                egui::epaint::Shape::Text(text) if text.galley.text().trim() == label => {
                    Some(Rect::from_min_size(text.pos, text.galley.size()))
                }
                egui::epaint::Shape::Vec(shapes) => {
                    shapes.iter().find_map(|shape| text_rect(shape, label))
                }
                _ => None,
            }
        }

        fn pointer(pos: Pos2, pressed: bool) -> egui::Event {
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            }
        }

        let ctx = egui::Context::default();
        theme::install_fonts(&ctx);
        let p = Palette::new(ThemeName::Mint);
        let mut editor_input = String::new();
        let mut action = None;
        let mut run = |time: f64, events: Vec<egui::Event>, action: &mut Option<ModalAction>| {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 900.0))),
                time: Some(time),
                events,
                ..Default::default()
            };
            let output = ctx.run_ui(raw, |ui| {
                draw_settings(
                    ui,
                    &p,
                    false,
                    true,
                    true,
                    ThemeName::Mint,
                    FilerFontSize::Standard,
                    "",
                    &mut editor_input,
                    None,
                    action,
                );
            });
            let rect = output
                .shapes
                .iter()
                .find_map(|clipped| text_rect(&clipped.shape, "特大"));
            output.drop_without_applying_deltas();
            rect
        };

        let pos = run(0.0, Vec::new(), &mut action)
            .expect("font-size control is visible")
            .center();
        run(0.1, vec![egui::Event::PointerMoved(pos)], &mut action);
        assert!(action.is_none());
        run(
            0.2,
            vec![egui::Event::PointerMoved(pos), pointer(pos, true)],
            &mut action,
        );
        assert!(action.is_none());
        run(
            0.3,
            vec![egui::Event::PointerMoved(pos), pointer(pos, false)],
            &mut action,
        );
        assert!(matches!(
            action,
            Some(ModalAction::SetFilerFontSize(FilerFontSize::ExtraLarge))
        ));
    }

    #[test]
    fn grid_cursor_moves_by_rows_and_clamps_partial_last_row() {
        let mut pane = Pane::new(PathBuf::from("/tmp"), SortSpec::default());
        pane.rows = (0..8)
            .map(|index| {
                test_entry(
                    &format!("f{index}"),
                    EntryKind::File,
                    &format!("/tmp/f{index}"),
                )
            })
            .collect();
        for _ in 0..5 {
            pane.move_grid_horizontal(1);
        }
        assert_eq!(pane.cursor, 5);
        pane.cursor = 4;
        pane.move_grid_row(1, 3);
        assert_eq!(pane.cursor, 7);
        pane.move_grid_row(1, 3);
        assert_eq!(pane.cursor, 7);
        pane.move_grid_row(-1, 3);
        assert_eq!(pane.cursor, 4);
        pane.move_grid_row(-1, 3);
        assert_eq!(pane.cursor, 1);
        pane.move_grid_row(-1, 3);
        assert_eq!(pane.cursor, 1);
        pane.move_grid_horizontal(-1);
        assert_eq!(pane.cursor, 0);
        pane.move_grid_horizontal(-1);
        assert_eq!(pane.cursor, 0);
    }

    #[test]
    fn thumbnail_shortcut_ignores_shift_period_and_accepts_text_only_dot() {
        let ctx = egui::Context::default();
        let run = |events: Vec<egui::Event>| {
            let mut triggered = false;
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 300.0))),
                events,
                ..Default::default()
            };
            ctx.run_ui(raw, |ui| {
                triggered = consume_thumbnail_shortcut(ui.ctx());
            })
            .drop_without_applying_deltas();
            triggered
        };
        let key = |modifiers| egui::Event::Key {
            key: Key::Period,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };
        assert!(!run(vec![
            key(Modifiers::SHIFT),
            egui::Event::Text(">".to_owned())
        ]));
        assert!(run(vec![
            key(Modifiers::NONE),
            egui::Event::Text(".".to_owned())
        ]));
        assert!(run(vec![egui::Event::Text(".".to_owned())]));
    }

    #[test]
    fn viewer_image_navigation_skips_non_images() {
        let rows = vec![
            Entry::parent_row(Path::new("/tmp")),
            test_entry("folder.png", EntryKind::Directory, "/tmp/folder.png"),
            test_entry("a.txt", EntryKind::File, "/tmp/a.txt"),
            test_entry("first.PNG", EntryKind::File, "/tmp/first.PNG"),
            test_entry("notes.txt", EntryKind::File, "/tmp/notes.txt"),
            test_entry("second.jpg", EntryKind::File, "/tmp/second.jpg"),
            test_entry("archive.zip", EntryKind::File, "/tmp/archive.zip"),
        ];
        assert_eq!(adjacent_image_index(&rows, 3, 1), Some(5));
        assert_eq!(adjacent_image_index(&rows, 5, -1), Some(3));
        assert_eq!(adjacent_image_index(&rows, 5, 1), None);
        assert_eq!(adjacent_image_index(&rows, 3, -1), None);
        assert_eq!(adjacent_image_index(&rows, 2, 1), Some(3));
        assert_eq!(adjacent_image_index(&rows, 6, -1), Some(5));
        assert_eq!(adjacent_image_index(&rows, 3, 0), None);
    }

    #[test]
    fn binary_page_bounds_and_hex_addresses_are_consistent() {
        assert_eq!(binary_visible_lines(0.0), 1);
        assert_eq!(binary_visible_lines(100.0), 5);
        assert_eq!(binary_max_offset(0, 10), 0);
        assert_eq!(binary_max_offset(100, 10), 0);
        assert_eq!(binary_max_offset(1000, 10), 848);
        assert_eq!(binary_needed_bytes(992, 10, 1000), 8);
        let mut hex = String::new();
        hex_dump_at(&mut hex, &[0u8, 1, 2, 3], 0);
        assert!(hex.starts_with("00000000  00 01 02 03"));
        let mut tail = String::new();
        hex_dump_at(&mut tail, &[0x41], 0x1f0);
        assert!(tail.starts_with("000001f0  41"));
        let binary = ViewerBinary::new(BinaryPreview {
            bytes: vec![0; 32],
            size: 128,
        });
        assert!(binary.covers(32));
        assert!(!binary.covers(33));
        assert_eq!(binary.visible_bytes(2).map(<[u8]>::len), Some(32));
    }

    #[test]
    fn text_search_matches_ascii_case_insensitively_per_line() {
        let matches = find_text_matches("Hello hello\nworld HELLO\n", "hello");
        let lines: Vec<usize> = matches.iter().map(|found| found.line).collect();
        assert_eq!(lines, [0, 0, 1]);
        assert!(find_text_matches("abc", "").is_empty());
        assert!(find_text_matches("abc", "xyz").is_empty());
    }

    #[test]
    fn text_layout_keeps_line_numbers_out_of_selectable_text() {
        let text_color = Color32::from_rgb(240, 240, 240);
        assert!(text_layout("", text_color, None).is_none());
        let job = text_layout("one\ntwo\n", text_color, None).unwrap();
        assert_eq!(job.text, "one\ntwo");
        assert_eq!(job.wrap.max_width, f32::INFINITY);
        assert!(!job.wrap.break_anywhere);
        assert!(job
            .sections
            .iter()
            .all(|section| section.format.color == text_color));
        let many = (1..=10)
            .map(|number| format!("line {number}"))
            .collect::<Vec<_>>()
            .join("\n");
        let plain = text_layout(&many, text_color, None).unwrap();
        assert_eq!(plain.text, many);
        assert!(!plain.text.contains(" 1  line 1\n"));
    }

    #[test]
    fn wrapped_text_layout_maps_source_lines_after_soft_wrap() {
        let ctx = egui::Context::default();
        theme::install_fonts(&ctx);
        let color = Color32::WHITE;
        let text = format!("short\n{}\nlast", "longword ".repeat(30));
        let job = text_layout(&text, color, Some(120.0)).unwrap();
        assert_eq!(job.wrap.max_width, 120.0);
        assert!(job.wrap.break_anywhere);
        let galley = ctx.fonts_mut(|fonts| fonts.layout_job(job));
        assert!(galley.rows.len() > 3, "the long line should soft-wrap");
        let starts = text_line_starts(&galley);
        assert_eq!(starts.len(), 3);
        assert!(starts.windows(2).all(|pair| pair[1] > pair[0]));
        assert_eq!(text_line_at_offset(&starts, 0.0), 0);
        assert_eq!(text_line_at_offset(&starts, starts[1]), 1);
        assert_eq!(text_line_at_offset(&starts, starts[2]), 2);
    }

    #[test]
    fn text_viewer_draws_the_wrapped_galley() {
        fn contains_wrapped_long_line(shape: &egui::epaint::Shape) -> bool {
            match shape {
                egui::epaint::Shape::Text(text) => {
                    text.galley.text().contains("longword") && text.galley.rows.len() > 3
                }
                egui::epaint::Shape::Vec(shapes) => shapes.iter().any(contains_wrapped_long_line),
                _ => false,
            }
        }

        let ctx = egui::Context::default();
        theme::install_fonts(&ctx);
        let p = Palette::new(ThemeName::Mint);
        let text = format!("short\n{}\nlast", "longword ".repeat(60));
        let mut viewer = viewer_for_scroll_test(0.0, 0.0);
        viewer.name = "wrapped.txt".to_owned();
        viewer.content = ViewerContent::Text(TextPreview {
            text: text.clone(),
            encoding: "UTF-8",
            truncated: false,
            size: text.len() as u64,
            replaced: false,
        });
        viewer.wrap_text = true;
        let mut action = None;
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 700.0))),
            ..Default::default()
        };
        let output = ctx.run_ui(raw, |ui| {
            draw_viewer(ui, &p, &mut viewer, &mut action, false);
        });
        assert!(
            output
                .shapes
                .iter()
                .any(|clipped| contains_wrapped_long_line(&clipped.shape)),
            "the long source line should be drawn as multiple wrapped rows"
        );
        let selectable = viewer.text_galley.as_ref().unwrap();
        assert!(selectable.rows.len() > 3);
        assert_eq!(
            selectable.text(),
            text,
            "line numbers must not belong to the selectable body"
        );
        fn collect_text(shape: &egui::epaint::Shape, out: &mut Vec<String>) {
            match shape {
                egui::epaint::Shape::Text(text) => out.push(text.galley.text().to_owned()),
                egui::epaint::Shape::Vec(shapes) => {
                    for shape in shapes {
                        collect_text(shape, out);
                    }
                }
                _ => {}
            }
        }
        let mut drawn = Vec::new();
        for clipped in &output.shapes {
            collect_text(&clipped.shape, &mut drawn);
        }
        for number in ["1", "2", "3"] {
            assert!(
                drawn.iter().any(|text| text == number),
                "line number {number} should be drawn separately"
            );
        }
        output.drop_without_applying_deltas();
    }

    #[test]
    fn text_viewer_selection_copy_excludes_line_numbers() {
        fn find_body_shape(
            shape: &egui::epaint::Shape,
            text: &str,
            found: &mut Option<(Pos2, Vec2)>,
        ) {
            match shape {
                egui::epaint::Shape::Text(shape) if shape.galley.text() == text => {
                    *found = Some((shape.pos, shape.galley.size()));
                }
                egui::epaint::Shape::Vec(shapes) => {
                    for shape in shapes {
                        find_body_shape(shape, text, found);
                    }
                }
                _ => {}
            }
        }

        fn run(
            ctx: &egui::Context,
            p: &Palette,
            viewer: &mut ViewerState,
            events: Vec<egui::Event>,
        ) -> egui::FullOutput {
            let mut action = None;
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 700.0))),
                events,
                ..Default::default()
            };
            ctx.run_ui(raw, |ui| {
                draw_viewer(ui, p, viewer, &mut action, false);
            })
        }

        let ctx = egui::Context::default();
        theme::install_fonts(&ctx);
        let p = Palette::new(ThemeName::Mint);
        let text = "alpha beta\ngamma delta\nlast line";
        let mut viewer = viewer_for_scroll_test(0.0, 0.0);
        viewer.name = "select.txt".to_owned();
        viewer.content = ViewerContent::Text(TextPreview {
            text: text.to_owned(),
            encoding: "UTF-8",
            truncated: false,
            size: text.len() as u64,
            replaced: false,
        });
        let output = run(&ctx, &p, &mut viewer, Vec::new());
        let mut body = None;
        for clipped in &output.shapes {
            find_body_shape(&clipped.shape, text, &mut body);
        }
        output.drop_without_applying_deltas();
        let (body_pos, body_size) = body.expect("the selectable body text should be drawn");
        let start = body_pos + Vec2::new(0.5, 4.0);
        let end = body_pos + body_size - Vec2::new(0.5, 0.5);
        run(
            &ctx,
            &p,
            &mut viewer,
            vec![
                egui::Event::PointerMoved(start),
                egui::Event::PointerButton {
                    pos: start,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
            ],
        )
        .drop_without_applying_deltas();
        run(&ctx, &p, &mut viewer, vec![egui::Event::PointerMoved(end)])
            .drop_without_applying_deltas();
        run(
            &ctx,
            &p,
            &mut viewer,
            vec![egui::Event::PointerButton {
                pos: end,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            }],
        )
        .drop_without_applying_deltas();
        let output = run(&ctx, &p, &mut viewer, vec![egui::Event::Copy]);
        let copied = output.platform_output.commands.iter().find_map(|command| {
            if let egui::OutputCommand::CopyText(text) = command {
                Some(text.clone())
            } else {
                None
            }
        });
        output.drop_without_applying_deltas();
        assert_eq!(copied.as_deref(), Some(text));
    }

    #[test]
    fn markdown_names_and_preview_toggle_are_limited_to_markdown_text() {
        assert!(is_markdown_name("README.md"));
        assert!(is_markdown_name("NOTES.MD"));
        assert!(is_markdown_name("guide.markdown"));
        assert!(is_markdown_name("manual.mkdn"));
        assert!(!is_markdown_name("notes.txt"));
        assert!(!is_markdown_name("README.md.bak"));
        #[cfg(not(windows))]
        assert_eq!(
            markdown_image_base_uri(Path::new("/tmp/docs/README.md")).as_deref(),
            Some("file:///tmp/docs/")
        );
        #[cfg(windows)]
        assert_eq!(
            markdown_image_base_uri(Path::new(r"C:\docs\README.md")).as_deref(),
            Some("file:///C:/docs/")
        );
        assert!(markdown_image_base_uri(Path::new("README.md")).is_none());

        let mut viewer = viewer_for_scroll_test(0.0, 0.0);
        viewer.content = ViewerContent::Text(TextPreview {
            text: "# title".to_owned(),
            encoding: "UTF-8",
            truncated: false,
            size: 7,
            replaced: false,
        });
        viewer.name = "notes.txt".to_owned();
        viewer.toggle_markdown_preview();
        assert!(!viewer.markdown_preview);
        assert!(viewer_is_searchable(&viewer));

        viewer.name = "notes.markdown".to_owned();
        viewer.wrap_text = true;
        viewer.search.open = true;
        viewer.scroll_x = 24.0;
        viewer.scroll_y = 60.0;
        viewer.scroll_dirty = false;
        viewer.toggle_markdown_preview();
        assert!(viewer.markdown_preview);
        assert!(viewer.markdown_preview_active());
        assert!(!viewer.search.open);
        assert_eq!((viewer.scroll_x, viewer.scroll_y), (0.0, 0.0));
        assert!(viewer.scroll_dirty);
        assert!(viewer.wrap_text);
        assert!(!viewer_is_searchable(&viewer));

        viewer.toggle_markdown_preview();
        assert!(!viewer.markdown_preview);
        assert!(viewer_is_searchable(&viewer));
    }

    #[test]
    fn markdown_preview_loads_a_relative_local_image() {
        let dir = std::env::temp_dir().join(format!(
            "spearmint-markdown-preview-images-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let image_path = dir.join("pixel.png");
        image::RgbaImage::from_pixel(8, 8, image::Rgba([220, 40, 80, 255]))
            .save(&image_path)
            .unwrap();
        let markdown = "![pixel](pixel.png)\n";
        let ctx = egui::Context::default();
        theme::install_fonts(&ctx);
        let p = Palette::new(ThemeName::Mint);
        let mut viewer = viewer_for_scroll_test(0.0, 0.0);
        viewer.path = dir.join("notes.md");
        viewer.name = "notes.md".to_owned();
        viewer.content = ViewerContent::Text(TextPreview {
            text: markdown.to_owned(),
            encoding: "UTF-8",
            truncated: false,
            size: markdown.len() as u64,
            replaced: false,
        });
        viewer.markdown_preview = true;
        let uri = format!(
            "{}pixel.png",
            markdown_image_base_uri(&viewer.path).unwrap()
        );
        let mut loaded = false;
        for _ in 0..80 {
            let mut action = None;
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 700.0))),
                ..Default::default()
            };
            let output = ctx.run_ui(raw, |ui| {
                draw_viewer(ui, &p, &mut viewer, &mut action, false);
            });
            output.drop_without_applying_deltas();
            if matches!(
                ctx.try_load_texture(
                    &uri,
                    egui::TextureOptions::default(),
                    egui::load::SizeHint::default()
                ),
                Ok(egui::load::TexturePoll::Ready { .. })
            ) {
                loaded = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(loaded, "the relative image should be loaded from {uri}");
    }

    #[test]
    fn markdown_preview_draws_formatted_content_instead_of_source() {
        fn collect_text(shape: &egui::epaint::Shape, out: &mut Vec<String>) {
            match shape {
                egui::epaint::Shape::Text(text) => out.push(text.galley.text().to_owned()),
                egui::epaint::Shape::Vec(shapes) => {
                    for shape in shapes {
                        collect_text(shape, out);
                    }
                }
                _ => {}
            }
        }

        let ctx = egui::Context::default();
        theme::install_fonts(&ctx);
        let p = Palette::new(ThemeName::Mint);
        let markdown = format!(
            "# Preview Heading\n\nA **bold** paragraph with `inline_code`.\n\n{}\n\n- first item\n- second item\n\n| Left | Right |\n| --- | ---: |\n| cell | 42 |\n\n```rust\nfn main() {{}}\n```\n",
            "wrapping-check ".repeat(30)
        );
        let mut viewer = viewer_for_scroll_test(0.0, 0.0);
        viewer.name = "README.md".to_owned();
        viewer.content = ViewerContent::Text(TextPreview {
            text: markdown.clone(),
            encoding: "UTF-8",
            truncated: false,
            size: markdown.len() as u64,
            replaced: false,
        });
        viewer.markdown_preview = true;
        let mut action = None;
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 700.0))),
            ..Default::default()
        };
        let output = ctx.run_ui(raw, |ui| {
            draw_viewer(ui, &p, &mut viewer, &mut action, false);
        });
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            collect_text(&clipped.shape, &mut texts);
        }
        let drawn = texts.join("\n");
        assert!(drawn.contains("Preview Heading"), "drawn text: {drawn:?}");
        assert!(drawn.contains("bold"), "drawn text: {drawn:?}");
        assert!(drawn.contains("inline_code"), "drawn text: {drawn:?}");
        assert!(drawn.contains("first item"), "drawn text: {drawn:?}");
        assert!(drawn.contains("second item"), "drawn text: {drawn:?}");
        assert!(drawn.contains("cell"), "drawn text: {drawn:?}");
        assert!(drawn.contains("42"), "drawn text: {drawn:?}");
        assert!(drawn.contains("fn main() {}"), "drawn text: {drawn:?}");
        assert!(!drawn.contains("# Preview Heading"));
        assert!(!drawn.contains("**bold**"));
        assert!(!drawn.contains("`inline_code`"));
        assert!(
            drawn.contains("wrapping-check"),
            "the long paragraph should be drawn"
        );
        assert_eq!(
            viewer.max_scroll_x, 0.0,
            "Markdown text should wrap without horizontal scrolling"
        );
        output.drop_without_applying_deltas();
    }

    #[test]
    fn sort_modal_selection_direction_and_spec() {
        let mut sort = SortModal {
            side: Side::Left,
            key: SortKey::Name,
            descending: false,
        };
        sort.move_selection(-1);
        assert_eq!(sort.key, SortKey::Modified);
        sort.move_selection(1);
        assert_eq!(sort.key, SortKey::Name);
        sort.set_direction(true);
        assert_eq!(sort.spec(), SortSpec::new(SortKey::Name, true));
        sort.move_selection(1);
        assert_eq!(sort.key, SortKey::Size);
        assert_eq!(sort.spec(), SortSpec::new(SortKey::Size, true));
    }

    #[test]
    fn sort_modal_does_not_hand_f_to_the_viewer_shortcut_handler() {
        let sort = Modal::Sort(SortModal {
            side: Side::Left,
            key: SortKey::Size,
            descending: false,
        });
        assert!(!viewer_shortcuts_apply(&Some(sort)));
        assert!(!viewer_shortcuts_apply(&None));
        assert!(viewer_shortcuts_apply(&Some(Modal::Viewer(
            viewer_for_scroll_test(0.0, 0.0),
        ))));
    }

    #[test]
    fn cursor_position_skips_parent_row_and_is_one_based() {
        let mut pane = Pane::new(PathBuf::from("/tmp"), SortSpec::default());
        let first = test_entry("a.txt", EntryKind::File, "/tmp/a.txt");
        let second = test_entry("b.txt", EntryKind::File, "/tmp/b.txt");
        pane.rows = vec![
            Entry::parent_row(Path::new("/")),
            first.clone(),
            second.clone(),
        ];
        pane.cursor = 0;
        assert_eq!(pane.cursor_position(), (0, 2));
        pane.cursor = 1;
        assert_eq!(pane.cursor_position(), (1, 2));
        pane.cursor = 2;
        assert_eq!(pane.cursor_position(), (2, 2));
        pane.rows = vec![first, second];
        pane.cursor = 0;
        assert_eq!(pane.cursor_position(), (1, 2));
        pane.rows.clear();
        assert_eq!(pane.cursor_position(), (0, 0));
    }

    #[test]
    fn returning_to_parent_restores_the_saved_parent_position() {
        let parent = PathBuf::from("/tmp/parent");
        let child = parent.join("child");
        let parent_listing = Listing {
            path: parent.clone(),
            parent: Some(PathBuf::from("/tmp")),
            entries: (1..=7)
                .map(|index| {
                    test_entry(
                        &format!("file{index}.txt"),
                        EntryKind::File,
                        &format!("/tmp/parent/file{index}.txt"),
                    )
                })
                .collect(),
            disk: None,
        };
        let child_listing = Listing {
            path: child.clone(),
            parent: Some(parent.clone()),
            entries: vec![test_entry(
                "inside.txt",
                EntryKind::File,
                "/tmp/parent/child/inside.txt",
            )],
            disk: None,
        };
        let mut pane = Pane::new(parent.clone(), SortSpec::default());
        pane.apply_listing(parent_listing.clone(), true, &LoadPurpose::Initial);
        pane.cursor = 5;
        pane.scroll_offset = 42.5;
        pane.scroll_to_cursor = false;
        pane.marked.insert(PathBuf::from("/tmp/parent/file1.txt"));
        pane.remember_position();

        pane.apply_listing(child_listing, true, &LoadPurpose::Navigate { select: None });
        pane.cursor = 0;
        pane.scroll_offset = 0.0;
        pane.remember_position();

        pane.apply_listing(
            parent_listing,
            true,
            &LoadPurpose::Parent {
                select: Some(child),
            },
        );
        assert_eq!(pane.cursor, 5);
        assert_eq!(pane.rows[pane.cursor].name, "file5.txt");
        assert_eq!(pane.scroll_offset, 42.5);
        assert!(pane.scroll_to_cursor);
        assert!(pane.marked.is_empty());
        assert!(!pane.loading);
        assert!(pane.loaded);
    }

    #[test]
    fn returning_to_a_shorter_parent_clamps_only_the_saved_cursor_row() {
        let parent = PathBuf::from("/tmp/parent");
        let mut pane = Pane::new(parent.clone(), SortSpec::default());
        let long_listing = Listing {
            path: parent.clone(),
            parent: Some(PathBuf::from("/tmp")),
            entries: (1..=10)
                .map(|index| {
                    test_entry(
                        &format!("file{index}.txt"),
                        EntryKind::File,
                        &format!("/tmp/parent/file{index}.txt"),
                    )
                })
                .collect(),
            disk: None,
        };
        pane.apply_listing(long_listing, true, &LoadPurpose::Initial);
        pane.cursor = 9;
        pane.scroll_offset = 802.5;
        pane.remember_position();
        let listing = Listing {
            path: parent,
            parent: Some(PathBuf::from("/tmp")),
            entries: ["file1.txt", "file2.txt"]
                .into_iter()
                .map(|name| test_entry(name, EntryKind::File, &format!("/tmp/parent/{name}")))
                .collect(),
            disk: None,
        };
        pane.apply_listing(listing, true, &LoadPurpose::Parent { select: None });
        assert_eq!(pane.rows.len(), 3);
        assert_eq!(pane.cursor, 2);
        assert_eq!(pane.rows[pane.cursor].name, "file2.txt");
        // The draw step clamps this to the smaller list's scroll range; the
        // remembered position itself intentionally does not invent a new row.
        assert_eq!(pane.scroll_offset, 802.5);
    }

    #[test]
    fn returning_without_a_saved_parent_position_selects_the_child_we_left() {
        let parent = PathBuf::from("/tmp/parent");
        let child = parent.join("child");
        let listing = Listing {
            path: parent.clone(),
            parent: Some(PathBuf::from("/tmp")),
            entries: vec![
                test_entry("child", EntryKind::Directory, "/tmp/parent/child"),
                test_entry("file1.txt", EntryKind::File, "/tmp/parent/file1.txt"),
            ],
            disk: None,
        };
        let mut pane = Pane::new(child.clone(), SortSpec::default());
        assert!(!pane.positions.contains_key(&parent));
        pane.apply_listing(
            listing,
            true,
            &LoadPurpose::Parent {
                select: Some(child.clone()),
            },
        );
        let child_index = pane
            .rows
            .iter()
            .position(|entry| entry.path == child)
            .unwrap();
        assert_eq!(pane.cursor, child_index);
        assert_eq!(pane.rows[pane.cursor].name, "child");
        assert_eq!(pane.scroll_offset, 0.0);
        assert!(pane.scroll_to_cursor);
    }

    #[test]
    fn history_availability_excludes_current_and_menu_title_names_pane() {
        let mut pane = Pane::new(PathBuf::from("/a"), SortSpec::default());
        pane.history = vec![PathBuf::from("/a")];
        assert!(!pane.has_history());
        pane.history.insert(0, PathBuf::from("/b"));
        assert!(pane.has_history());

        let mut menu = MenuModal::new(MenuKind::History, Vec::new(), Side::Left);
        assert_eq!(
            Modal::Menu(menu.clone()).title(),
            "履歴へジャンプ（左ペイン）"
        );
        menu.active_side = Side::Right;
        assert_eq!(
            Modal::Menu(menu.clone()).title(),
            "履歴へジャンプ（右ペイン）"
        );
        assert!(menu.scroll_reset);
    }

    fn viewer_for_scroll_test(max_x: f32, max_y: f32) -> ViewerState {
        ViewerState {
            path: PathBuf::from("/tmp/viewer-test"),
            source_path: None,
            name: "test".to_owned(),
            request_id: 0,
            content: ViewerContent::Loading,
            search: Box::new(ViewerSearch::default()),
            text_galley: None,
            wrap_text: false,
            text_job_width: None,
            text_line_starts: Vec::new(),
            markdown_preview: false,
            markdown_cache: Rc::new(RefCell::new(egui_commonmark::CommonMarkCache::default())),
            exif_open: false,
            scroll_x: 0.0,
            scroll_y: 0.0,
            max_scroll_x: max_x,
            max_scroll_y: max_y,
            scroll_dirty: false,
            scroll_to_bottom: false,
            fit: false,
            zoom: 1.0,
            fit_scale: 0.0,
            image_rotation: 0,
            view_width: 0.0,
            view_height: 400.0,
        }
    }

    #[test]
    fn viewer_scroll_is_clamped_to_content_bounds() {
        let mut viewer = viewer_for_scroll_test(40.0, 100.0);
        viewer.scroll_y = 100.0;
        assert!(!viewer.scroll_by(0.0, 19.0));
        assert_eq!(viewer.scroll_y, 100.0);
        assert!(!viewer.scroll_dirty);
        assert!(!viewer.scroll_by(0.0, 300.0));

        viewer.scroll_y = 90.0;
        assert!(viewer.scroll_by(0.0, 19.0));
        assert_eq!(viewer.scroll_y, 100.0);
        viewer.scroll_y = 0.0;
        assert!(!viewer.scroll_by(0.0, -19.0));

        viewer.scroll_x = 0.0;
        assert!(viewer.scroll_by(64.0, 0.0));
        assert_eq!(viewer.scroll_x, 40.0);
        assert!(!viewer.scroll_by(32.0, 0.0));
        assert_eq!(viewer.scroll_x, 40.0);

        viewer.scroll_y = 80.0;
        viewer.scroll_to_bottom = false;
        assert!(viewer.scroll_by(-1.0e9, -1.0e9));
        assert_eq!((viewer.scroll_x, viewer.scroll_y), (0.0, 0.0));
    }

    #[test]
    fn replacing_viewer_image_keeps_the_previous_frame_and_view_state() {
        let ctx = egui::Context::default();
        let texture = ctx.load_texture(
            "viewer-old-image",
            egui::ColorImage::from_rgba_unmultiplied([1, 1], &[255, 0, 0, 255]),
            egui::TextureOptions::LINEAR,
        );
        let mut viewer = viewer_for_scroll_test(40.0, 100.0);
        viewer.content = ViewerContent::Image(ViewerImage {
            texture,
            width: 1200,
            height: 800,
            file_size: 1234,
            format: "PNG".to_owned(),
            exif: ImageExif::default(),
        });
        viewer.fit = false;
        viewer.zoom = 2.0;
        viewer.scroll_x = 12.0;
        viewer.scroll_y = 34.0;
        viewer.begin_replacement(
            PathBuf::from("/tmp/next.png"),
            "next.png".to_owned(),
            42,
            None,
        );
        assert_eq!(viewer.path, PathBuf::from("/tmp/next.png"));
        assert_eq!(viewer.name, "next.png");
        assert_eq!(viewer.request_id, 42);
        match &viewer.content {
            ViewerContent::Image(image) => {
                assert_eq!((image.width, image.height), (1200, 800));
            }
            _ => panic!("previous image must stay visible while the next one loads"),
        }
        assert!(!viewer.fit);
        assert_eq!(viewer.zoom, 2.0);
        assert_eq!((viewer.scroll_x, viewer.scroll_y), (12.0, 34.0));
    }

    #[test]
    fn image_rotation_uvs_map_clockwise_turns() {
        assert_eq!(
            image_rotation_uvs(0),
            [
                Pos2::new(0.0, 0.0),
                Pos2::new(1.0, 0.0),
                Pos2::new(1.0, 1.0),
                Pos2::new(0.0, 1.0),
            ]
        );
        assert_eq!(
            image_rotation_uvs(1),
            [
                Pos2::new(0.0, 1.0),
                Pos2::new(0.0, 0.0),
                Pos2::new(1.0, 0.0),
                Pos2::new(1.0, 1.0),
            ]
        );
        assert_eq!(
            image_rotation_uvs(2),
            [
                Pos2::new(1.0, 1.0),
                Pos2::new(0.0, 1.0),
                Pos2::new(0.0, 0.0),
                Pos2::new(1.0, 0.0),
            ]
        );
        assert_eq!(
            image_rotation_uvs(3),
            [
                Pos2::new(1.0, 0.0),
                Pos2::new(1.0, 1.0),
                Pos2::new(0.0, 1.0),
                Pos2::new(0.0, 0.0),
            ]
        );
        assert_eq!(image_rotation_uvs(4), image_rotation_uvs(0));
        assert_eq!(image_rotation_uvs(5), image_rotation_uvs(1));
        assert_eq!(image_rotation_uvs(6), image_rotation_uvs(2));
        assert_eq!(image_rotation_uvs(7), image_rotation_uvs(3));
        assert_eq!(
            oriented_image_size(200.0, 100.0, 0),
            Vec2::new(200.0, 100.0)
        );
        assert_eq!(
            oriented_image_size(200.0, 100.0, 1),
            Vec2::new(100.0, 200.0)
        );
        assert_eq!(
            oriented_image_size(200.0, 100.0, 2),
            Vec2::new(200.0, 100.0)
        );
        assert_eq!(
            oriented_image_size(200.0, 100.0, 3),
            Vec2::new(100.0, 200.0)
        );
    }

    #[test]
    fn image_rotation_cycles_and_centers_the_zoomed_view() {
        let ctx = egui::Context::default();
        let texture = ctx.load_texture(
            "viewer-rotation-texture",
            egui::ColorImage::from_rgba_unmultiplied([1, 1], &[255, 0, 0, 255]),
            egui::TextureOptions::LINEAR,
        );
        let mut viewer = viewer_for_scroll_test(0.0, 0.0);
        viewer.content = ViewerContent::Image(ViewerImage {
            texture,
            width: 200,
            height: 100,
            file_size: 1234,
            format: "PNG".to_owned(),
            exif: ImageExif::default(),
        });
        viewer.fit = true;
        viewer.rotate_image(true);
        assert_eq!(viewer.image_rotation, 1);
        assert!(viewer.fit);
        assert_eq!(viewer.fit_scale, 0.0);
        for _ in 0..3 {
            viewer.rotate_image(true);
        }
        assert_eq!(viewer.image_rotation, 0);
        viewer.rotate_image(false);
        assert_eq!(viewer.image_rotation, 3);
        viewer.image_rotation = 0;
        viewer.fit = false;
        viewer.zoom = 1.0;
        viewer.max_scroll_x = 100.0;
        viewer.max_scroll_y = 0.0;
        viewer.scroll_x = 0.0;
        viewer.scroll_y = 0.0;
        viewer.rotate_image(true);
        assert_eq!(viewer.zoom, 1.0);
        assert_eq!(viewer.image_rotation, 1);
        assert_eq!(viewer.max_scroll_x, 0.0);
        assert_eq!(viewer.max_scroll_y, 100.0);
        assert_eq!(viewer.scroll_x, 0.0);
        assert_eq!(viewer.scroll_y, 50.0);
    }

    #[test]
    fn image_viewer_draws_the_rotated_texture_with_swapped_bounds() {
        fn find_texture_mesh(
            shape: &egui::epaint::Shape,
            id: egui::TextureId,
        ) -> Option<&egui::Mesh> {
            match shape {
                egui::epaint::Shape::Mesh(mesh) if mesh.texture_id == id => Some(mesh),
                egui::epaint::Shape::Vec(shapes) => {
                    shapes.iter().find_map(|shape| find_texture_mesh(shape, id))
                }
                _ => None,
            }
        }

        let ctx = egui::Context::default();
        theme::install_fonts(&ctx);
        let p = Palette::new(ThemeName::Mint);
        let texture = ctx.load_texture(
            "viewer-rotated-image",
            egui::ColorImage::from_rgba_unmultiplied([2, 1], &[255, 0, 0, 255, 0, 255, 0, 255]),
            egui::TextureOptions::LINEAR,
        );
        let texture_id = texture.id();
        let mut viewer = viewer_for_scroll_test(0.0, 0.0);
        viewer.name = "rotated.png".to_owned();
        viewer.content = ViewerContent::Image(ViewerImage {
            texture,
            width: 200,
            height: 100,
            file_size: 1234,
            format: "PNG".to_owned(),
            exif: ImageExif::default(),
        });
        viewer.fit = true;
        viewer.image_rotation = 1;
        let mut action = None;
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 700.0))),
            ..Default::default()
        };
        let output = ctx.run_ui(raw, |ui| {
            draw_viewer(ui, &p, &mut viewer, &mut action, false);
        });
        let mesh = output
            .shapes
            .iter()
            .find_map(|clipped| find_texture_mesh(&clipped.shape, texture_id))
            .expect("the rotated image texture should be drawn");
        let min_x = mesh
            .vertices
            .iter()
            .map(|vertex| vertex.pos.x)
            .fold(f32::INFINITY, f32::min);
        let max_x = mesh
            .vertices
            .iter()
            .map(|vertex| vertex.pos.x)
            .fold(f32::NEG_INFINITY, f32::max);
        let min_y = mesh
            .vertices
            .iter()
            .map(|vertex| vertex.pos.y)
            .fold(f32::INFINITY, f32::min);
        let max_y = mesh
            .vertices
            .iter()
            .map(|vertex| vertex.pos.y)
            .fold(f32::NEG_INFINITY, f32::max);
        let width = max_x - min_x;
        let height = max_y - min_y;
        assert!(
            (height / width - 2.0).abs() < 0.01,
            "a 200x100 image rotated 90 degrees should be twice as tall as wide"
        );
        let uv_at = |x: f32, y: f32| -> Pos2 {
            mesh.vertices
                .iter()
                .find(|vertex| (vertex.pos.x - x).abs() < 0.01 && (vertex.pos.y - y).abs() < 0.01)
                .expect("mesh should have a vertex at each corner")
                .uv
        };
        assert_eq!(uv_at(min_x, min_y), Pos2::new(0.0, 1.0));
        assert_eq!(uv_at(max_x, min_y), Pos2::new(0.0, 0.0));
        assert_eq!(uv_at(max_x, max_y), Pos2::new(1.0, 0.0));
        assert_eq!(uv_at(min_x, max_y), Pos2::new(1.0, 1.0));
        assert!(viewer.fit_scale > 0.0);
        assert_eq!(viewer.image_rotation, 1);
        output.drop_without_applying_deltas();

        viewer.rotate_image(true);
        assert_eq!(viewer.image_rotation, 2);
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 700.0))),
            ..Default::default()
        };
        let output = ctx.run_ui(raw, |ui| {
            draw_viewer(ui, &p, &mut viewer, &mut action, false);
        });
        let mesh = output
            .shapes
            .iter()
            .find_map(|clipped| find_texture_mesh(&clipped.shape, texture_id))
            .expect("the 180-degree rotated image texture should be drawn");
        let min_x = mesh
            .vertices
            .iter()
            .map(|vertex| vertex.pos.x)
            .fold(f32::INFINITY, f32::min);
        let max_x = mesh
            .vertices
            .iter()
            .map(|vertex| vertex.pos.x)
            .fold(f32::NEG_INFINITY, f32::max);
        let min_y = mesh
            .vertices
            .iter()
            .map(|vertex| vertex.pos.y)
            .fold(f32::INFINITY, f32::min);
        let max_y = mesh
            .vertices
            .iter()
            .map(|vertex| vertex.pos.y)
            .fold(f32::NEG_INFINITY, f32::max);
        assert!(((max_y - min_y) / (max_x - min_x) - 0.5).abs() < 0.01);
        let uv_at = |x: f32, y: f32| -> Pos2 {
            mesh.vertices
                .iter()
                .find(|vertex| (vertex.pos.x - x).abs() < 0.01 && (vertex.pos.y - y).abs() < 0.01)
                .expect("mesh should have a vertex at each corner")
                .uv
        };
        assert_eq!(uv_at(min_x, min_y), Pos2::new(1.0, 1.0));
        assert_eq!(uv_at(max_x, min_y), Pos2::new(0.0, 1.0));
        assert_eq!(uv_at(max_x, max_y), Pos2::new(0.0, 0.0));
        assert_eq!(uv_at(min_x, max_y), Pos2::new(1.0, 0.0));
        output.drop_without_applying_deltas();
    }

    #[test]
    fn pdf_page_fits_view_controls_arrow_page_navigation() {
        let ctx = egui::Context::default();
        let texture = ctx.load_texture(
            "viewer-pdf-fit-check",
            egui::ColorImage::from_rgba_unmultiplied([1, 1], &[255, 255, 255, 255]),
            egui::TextureOptions::LINEAR,
        );
        let mut viewer = viewer_for_scroll_test(0.0, 0.0);
        viewer.content = ViewerContent::Pdf(PdfViewer {
            texture,
            width: 400,
            height: 200,
            page_index: 0,
            page_count: 2,
            file_size: 1234,
            data: Arc::new(Vec::new()),
            pending: None,
            error: None,
            search_text: None,
        });
        viewer.view_width = 800.0;
        viewer.view_height = 600.0;
        let fits = |viewer: &ViewerState| match &viewer.content {
            ViewerContent::Pdf(pdf) => pdf_page_fits_view(viewer, pdf),
            _ => false,
        };
        viewer.fit = true;
        viewer.fit_scale = 1.0;
        assert!(fits(&viewer));
        viewer.fit_scale = 2.1;
        assert!(!fits(&viewer), "too tall to fit");
        viewer.fit_scale = 2.0;
        assert!(fits(&viewer), "exactly fitting the view is still fitting");
        viewer.fit = false;
        viewer.zoom = 1.0;
        assert!(
            fits(&viewer),
            "a 100% page that fits can also page with arrows"
        );
        viewer.image_rotation = 1;
        viewer.zoom = 1.5;
        assert!(fits(&viewer));
        viewer.zoom = 1.6;
        assert!(!fits(&viewer), "rotated page overflows height");
        viewer.image_rotation = 0;
        viewer.zoom = 2.0;
        assert!(fits(&viewer));
        viewer.zoom = 2.1;
        assert!(!fits(&viewer));
    }

    #[test]
    fn pdf_search_matches_ignore_case_and_layout_whitespace() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pdf/searchable.pdf");
        let pages = fs::extract_pdf_text(Arc::new(std::fs::read(path).unwrap())).unwrap();

        let needle = find_pdf_matches(&pages, "NEEDLE");
        assert_eq!(
            needle
                .iter()
                .map(|found| found.page_index)
                .collect::<Vec<_>>(),
            vec![0, 1]
        );
        assert!(needle.iter().all(|found| !found.boxes.is_empty()));
        for found in &needle {
            let page = &pages[found.page_index];
            for bounds in &found.boxes {
                assert!(bounds[0] >= 0.0 && bounds[1] >= 0.0);
                assert!(bounds[2] > bounds[0] && bounds[3] > bounds[1]);
                assert!(bounds[2] <= page.width && bounds[3] <= page.height);
            }
        }

        let alpha = find_pdf_matches(&pages, "alpha");
        assert_eq!(alpha.len(), 2);
        assert!(alpha.iter().all(|found| found.page_index == 0));
        assert_eq!(find_pdf_matches(&pages, "A L P H A").len(), 2);
        assert_eq!(find_pdf_matches(&pages, "Alpha beta").len(), 1);
        assert_eq!(find_pdf_matches(&pages, "PDF Search").len(), 1);
        assert_eq!(find_pdf_matches(&pages, "search PDF").len(), 0);
        assert_eq!(find_pdf_matches(&pages, "theta").len(), 3);
        assert!(find_pdf_matches(&pages, "theta")
            .iter()
            .all(|found| found.page_index == 1));
        assert!(find_pdf_matches(&pages, "not in this document").is_empty());
        assert!(find_pdf_matches(&pages, " \n\t ").is_empty());
        assert!(find_pdf_matches(&[], "needle").is_empty());
    }

    #[test]
    fn pdf_search_moves_between_pages_and_wraps() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pdf/searchable.pdf");
        let pages = fs::extract_pdf_text(Arc::new(std::fs::read(path).unwrap())).unwrap();
        let ctx = egui::Context::default();
        let texture = ctx.load_texture(
            "viewer-pdf-search-nav",
            egui::ColorImage::from_rgba_unmultiplied([1, 1], &[255, 255, 255, 255]),
            egui::TextureOptions::LINEAR,
        );
        let mut viewer = viewer_for_scroll_test(0.0, 0.0);
        viewer.content = ViewerContent::Pdf(PdfViewer {
            texture,
            width: 300,
            height: 200,
            page_index: 0,
            page_count: 2,
            file_size: 1,
            data: Arc::new(Vec::new()),
            pending: None,
            error: None,
            search_text: Some(Arc::new(pages)),
        });
        assert!(viewer_is_searchable(&viewer));
        viewer.search.query = "needle".to_owned();
        assert_eq!(apply_pdf_search(&mut viewer, true), None);
        assert_eq!(viewer.search.pdf_current, Some(0));
        assert_eq!(viewer.search.status.as_deref(), Some("1 / 2 件"));
        assert_eq!(apply_pdf_search(&mut viewer, true), Some(1));
        assert_eq!(viewer.search.pdf_current, Some(1));
        assert_eq!(viewer.search.status.as_deref(), Some("2 / 2 件"));
        let ViewerContent::Pdf(pdf) = &mut viewer.content else {
            unreachable!();
        };
        pdf.page_index = 1;
        assert_eq!(apply_pdf_search(&mut viewer, true), Some(0));
        assert_eq!(viewer.search.pdf_current, Some(0));
        let ViewerContent::Pdf(pdf) = &mut viewer.content else {
            unreachable!();
        };
        pdf.page_index = 0;
        assert_eq!(apply_pdf_search(&mut viewer, false), Some(1));
        assert_eq!(viewer.search.pdf_current, Some(1));
        let ViewerContent::Pdf(pdf) = &mut viewer.content else {
            unreachable!();
        };
        pdf.page_index = 1;
        assert_eq!(apply_pdf_search(&mut viewer, false), Some(0));
        assert_eq!(viewer.search.pdf_current, Some(0));
        let ViewerContent::Pdf(pdf) = &mut viewer.content else {
            unreachable!();
        };
        pdf.page_index = 0;

        viewer.search.query = "theta".to_owned();
        assert_eq!(apply_pdf_search(&mut viewer, true), Some(1));
        assert_eq!(viewer.search.pdf_current, Some(0));
        assert_eq!(viewer.search.status.as_deref(), Some("1 / 3 件"));
        let ViewerContent::Pdf(pdf) = &mut viewer.content else {
            unreachable!();
        };
        pdf.page_index = 1;
        assert_eq!(apply_pdf_search(&mut viewer, true), None);
        assert_eq!(viewer.search.pdf_current, Some(1));
        assert_eq!(viewer.search.status.as_deref(), Some("2 / 3 件"));

        viewer.search.query = "absent".to_owned();
        assert_eq!(apply_pdf_search(&mut viewer, true), None);
        assert_eq!(viewer.search.pdf_current, None);
        assert_eq!(viewer.search.status.as_deref(), Some("見つかりません"));
        assert!(viewer.search.error);
        viewer.search.query.clear();
        assert_eq!(apply_pdf_search(&mut viewer, true), None);
        assert_eq!(
            viewer.search.status.as_deref(),
            Some("検索文字列を入力してください")
        );
    }

    #[test]
    fn pdf_search_highlight_bounds_follow_page_rotation() {
        let draw = Rect::from_min_size(Pos2::new(10.0, 20.0), Vec2::new(200.0, 100.0));
        let bounds = [30.0, 20.0, 120.0, 60.0];
        let expected = [
            Rect::from_min_max(Pos2::new(30.0, 30.0), Pos2::new(90.0, 50.0)),
            Rect::from_min_max(Pos2::new(150.0, 30.0), Pos2::new(190.0, 60.0)),
            Rect::from_min_max(Pos2::new(130.0, 90.0), Pos2::new(190.0, 110.0)),
            Rect::from_min_max(Pos2::new(30.0, 80.0), Pos2::new(70.0, 110.0)),
        ];
        for (rotation, expected) in expected.into_iter().enumerate() {
            let actual =
                pdf_bounds_to_display_rect(draw, bounds, 300.0, 200.0, rotation as u8).unwrap();
            assert!((actual.min.x - expected.min.x).abs() < 0.001);
            assert!((actual.min.y - expected.min.y).abs() < 0.001);
            assert!((actual.max.x - expected.max.x).abs() < 0.001);
            assert!((actual.max.y - expected.max.y).abs() < 0.001);
        }
        let clamped =
            pdf_bounds_to_display_rect(draw, [-50.0, -20.0, 500.0, 400.0], 300.0, 200.0, 0)
                .unwrap();
        assert_eq!(clamped, draw);
        assert!(pdf_bounds_to_display_rect(draw, bounds, 0.0, 200.0, 0).is_none());
        assert!(
            pdf_bounds_to_display_rect(draw, [30.0, 20.0, 30.0, 60.0], 300.0, 200.0, 0).is_none()
        );
    }

    #[test]
    fn pdf_viewer_draws_search_highlights_and_status() {
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pdf/searchable.pdf");
        let Preview::Pdf(preview) = fs::preview_file(&fixture).unwrap() else {
            panic!("search fixture should be a PDF");
        };
        let pages = fs::extract_pdf_text(preview.data.clone()).unwrap();
        let ctx = egui::Context::default();
        theme::install_fonts(&ctx);
        let p = Palette::new(ThemeName::Mint);
        let color = egui::ColorImage::from_rgba_unmultiplied(
            [preview.page.width, preview.page.height],
            &preview.page.pixels,
        );
        let texture = ctx.load_texture(
            "viewer-pdf-search-draw",
            color,
            egui::TextureOptions::LINEAR,
        );
        let texture_id = texture.id();
        let mut viewer = viewer_for_scroll_test(0.0, 0.0);
        viewer.name = "searchable.pdf".to_owned();
        viewer.content = ViewerContent::Pdf(PdfViewer {
            texture,
            width: preview.page.width,
            height: preview.page.height,
            page_index: 0,
            page_count: preview.page.page_count,
            file_size: preview.file_size,
            data: preview.data,
            pending: None,
            error: None,
            search_text: Some(Arc::new(pages)),
        });
        viewer.fit = true;
        viewer.image_rotation = 1;
        viewer.search.open = true;
        viewer.search.query = "alpha".to_owned();
        assert_eq!(apply_pdf_search(&mut viewer, true), None);
        let mut action = None;
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 700.0))),
            ..Default::default()
        };
        let output = ctx.run_ui(raw, |ui| {
            draw_viewer(ui, &p, &mut viewer, &mut action, false);
        });

        fn collect(
            shape: &egui::epaint::Shape,
            texts: &mut Vec<String>,
            rects: &mut Vec<egui::epaint::RectShape>,
            meshes: &mut Vec<egui::Mesh>,
        ) {
            match shape {
                egui::epaint::Shape::Text(text) => texts.push(text.galley.text().to_owned()),
                egui::epaint::Shape::Rect(rect) => rects.push(rect.clone()),
                egui::epaint::Shape::Mesh(mesh) => meshes.push(mesh.as_ref().clone()),
                egui::epaint::Shape::Vec(shapes) => {
                    for shape in shapes {
                        collect(shape, texts, rects, meshes);
                    }
                }
                _ => {}
            }
        }

        let mut texts = Vec::new();
        let mut rects = Vec::new();
        let mut meshes = Vec::new();
        for clipped in &output.shapes {
            collect(&clipped.shape, &mut texts, &mut rects, &mut meshes);
        }
        let drawn = texts.join("\n");
        assert!(drawn.contains("1 / 2 件"), "drawn: {drawn}");

        let current_color = Color32::from_rgba_unmultiplied(255, 142, 0, 120);
        let other_color = Color32::from_rgba_unmultiplied(255, 218, 0, 65);
        let current: Vec<_> = rects
            .iter()
            .filter(|rect| rect.fill == current_color)
            .collect();
        let others: Vec<_> = rects
            .iter()
            .filter(|rect| rect.fill == other_color)
            .collect();
        assert_eq!(current.len(), 1);
        assert_eq!(others.len(), 1);

        let mesh = meshes
            .iter()
            .find(|mesh| mesh.texture_id == texture_id)
            .expect("the PDF page texture should be drawn");
        let mesh_bounds = Rect::from_min_max(
            Pos2::new(
                mesh.vertices
                    .iter()
                    .map(|v| v.pos.x)
                    .fold(f32::INFINITY, f32::min),
                mesh.vertices
                    .iter()
                    .map(|v| v.pos.y)
                    .fold(f32::INFINITY, f32::min),
            ),
            Pos2::new(
                mesh.vertices
                    .iter()
                    .map(|v| v.pos.x)
                    .fold(f32::NEG_INFINITY, f32::max),
                mesh.vertices
                    .iter()
                    .map(|v| v.pos.y)
                    .fold(f32::NEG_INFINITY, f32::max),
            ),
        );
        for rect in current.iter().chain(others.iter()) {
            assert!(rect.rect.width() > 1.0 && rect.rect.height() > 0.5);
            assert!(
                mesh_bounds.contains_rect(rect.rect),
                "{:?} not in {:?}",
                rect.rect,
                mesh_bounds
            );
        }
        assert_ne!(current[0].rect, others[0].rect);
        output.drop_without_applying_deltas();
    }

    #[test]
    fn pdf_viewer_draws_the_page_uses_metadata_and_rotates() {
        fn find_texture_mesh(
            shape: &egui::epaint::Shape,
            texture_id: egui::TextureId,
        ) -> Option<egui::Mesh> {
            match shape {
                egui::epaint::Shape::Mesh(mesh) if mesh.texture_id == texture_id => {
                    Some(mesh.as_ref().clone())
                }
                egui::epaint::Shape::Vec(shapes) => shapes
                    .iter()
                    .find_map(|shape| find_texture_mesh(shape, texture_id)),
                _ => None,
            }
        }

        fn collect_text(shape: &egui::epaint::Shape, out: &mut Vec<String>) {
            match shape {
                egui::epaint::Shape::Text(text) => out.push(text.galley.text().to_owned()),
                egui::epaint::Shape::Vec(shapes) => {
                    for shape in shapes {
                        collect_text(shape, out);
                    }
                }
                _ => {}
            }
        }

        let ctx = egui::Context::default();
        theme::install_fonts(&ctx);
        let p = Palette::new(ThemeName::Mint);
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pdf/two_pages.pdf");
        let Preview::Pdf(preview) = fs::preview_file(&fixture).unwrap() else {
            panic!("fixture should be detected as PDF");
        };
        assert_eq!(preview.page.page_count, 2);
        let texture = ctx.load_texture(
            "viewer-pdf-test",
            egui::ColorImage::from_rgba_unmultiplied(
                [preview.page.width, preview.page.height],
                &preview.page.pixels,
            ),
            egui::TextureOptions::LINEAR,
        );
        let texture_id = texture.id();
        let mut viewer = viewer_for_scroll_test(0.0, 0.0);
        viewer.name = "document.pdf".to_owned();
        viewer.content = ViewerContent::Pdf(PdfViewer {
            texture,
            width: preview.page.width,
            height: preview.page.height,
            page_index: preview.page.page_index,
            page_count: preview.page.page_count,
            file_size: preview.file_size,
            data: preview.data,
            pending: None,
            error: None,
            search_text: None,
        });
        viewer.fit = true;
        viewer.image_rotation = 1;
        let mut action = None;
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 700.0))),
            ..Default::default()
        };
        let output = ctx.run_ui(raw, |ui| {
            draw_viewer(ui, &p, &mut viewer, &mut action, false);
        });
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            collect_text(&clipped.shape, &mut texts);
        }
        let drawn = texts.join("\n");
        assert!(drawn.contains("PDF ・ 1/2 ページ"), "drawn: {drawn}");
        assert!(drawn.contains("回転 90°"), "drawn: {drawn}");
        assert!(
            drawn.contains("PgUp/PgDn: 前 / 次のページ（画面内に収まっているときは ↑↓ も）"),
            "drawn: {drawn}"
        );
        let mesh = output
            .shapes
            .iter()
            .find_map(|clipped| find_texture_mesh(&clipped.shape, texture_id))
            .expect("the PDF page texture should be drawn");
        let width = mesh
            .vertices
            .iter()
            .map(|vertex| vertex.pos.x)
            .fold(f32::NEG_INFINITY, f32::max)
            - mesh
                .vertices
                .iter()
                .map(|vertex| vertex.pos.x)
                .fold(f32::INFINITY, f32::min);
        let height = mesh
            .vertices
            .iter()
            .map(|vertex| vertex.pos.y)
            .fold(f32::NEG_INFINITY, f32::max)
            - mesh
                .vertices
                .iter()
                .map(|vertex| vertex.pos.y)
                .fold(f32::INFINITY, f32::min);
        assert!(
            (height / width - 2.0).abs() < 0.01,
            "a 400x200 PDF page rotated 90 degrees should be twice as tall as wide"
        );
        assert!(viewer.fit_scale > 0.0);
        assert_eq!(viewer.image_rotation, 1);
        assert!(viewer.view_width > 0.0);
        let fits_after_draw = match &viewer.content {
            ViewerContent::Pdf(pdf) => pdf_page_fits_view(&viewer, pdf),
            _ => false,
        };
        assert!(
            fits_after_draw,
            "the draw pass should record the available view size"
        );
        output.drop_without_applying_deltas();
    }

    #[test]
    fn replacing_with_a_remote_image_tracks_the_original_remote_source() {
        let remote = remote::encode(&remote::parse_target("alice@host:/srv/next.png").unwrap());
        let cache = PathBuf::from("/tmp/spearmint-remote/item-next.png");
        let mut viewer = viewer_for_scroll_test(0.0, 0.0);
        viewer.source_path = Some(remote::encode(
            &remote::parse_target("alice@host:/srv/previous.png").unwrap(),
        ));
        viewer.begin_replacement(
            cache.clone(),
            "next.png".to_owned(),
            43,
            Some(remote.clone()),
        );
        assert_eq!(viewer.path, cache);
        assert_eq!(viewer.source_path, Some(remote));
        assert_eq!(viewer.name, "next.png");
        assert_eq!(viewer.request_id, 43);
    }

    #[test]
    fn video_fullscreen_hides_transport_and_uses_the_full_height() {
        fn video_viewer() -> ViewerState {
            let mut viewer = viewer_for_scroll_test(0.0, 0.0);
            viewer.name = "clip.mp4".to_owned();
            viewer.content = ViewerContent::Video(ViewerVideo {
                info: crate::video::VideoInfo {
                    width: 1280,
                    height: 720,
                    duration: Some(Duration::from_secs(100)),
                    has_audio: true,
                    format: "MP4".to_owned(),
                    size: 0,
                },
                texture: None,
                position: Duration::from_secs(10),
                paused: false,
                finished: false,
                scrub: None,
            });
            viewer
        }

        fn collect_texts(shape: &egui::epaint::Shape, texts: &mut Vec<String>) {
            match shape {
                egui::epaint::Shape::Text(text) => texts.push(text.galley.text().to_owned()),
                egui::epaint::Shape::Vec(shapes) => {
                    for shape in shapes {
                        collect_texts(shape, texts);
                    }
                }
                _ => {}
            }
        }

        fn rendered(fullscreen: bool) -> (String, f32) {
            let ctx = egui::Context::default();
            theme::install_fonts(&ctx);
            let p = Palette::new(ThemeName::Mint);
            let mut viewer = video_viewer();
            let mut action = None;
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 600.0))),
                ..Default::default()
            };
            let output = ctx.run_ui(raw, |ui| {
                draw_viewer(ui, &p, &mut viewer, &mut action, fullscreen);
            });
            let mut texts = Vec::new();
            for clipped in &output.shapes {
                collect_texts(&clipped.shape, &mut texts);
            }
            let height = viewer.view_height;
            output.drop_without_applying_deltas();
            (texts.join("\n"), height)
        }

        let (fullscreen_texts, fullscreen_height) = rendered(true);
        assert!(!fullscreen_texts.contains("一時停止"), "{fullscreen_texts}");
        assert!(!fullscreen_texts.contains("5秒戻る"), "{fullscreen_texts}");
        assert!(!fullscreen_texts.contains("再生中"), "{fullscreen_texts}");

        let (normal_texts, normal_height) = rendered(false);
        assert!(normal_texts.contains("一時停止"), "{normal_texts}");
        assert!(normal_texts.contains("5秒戻る"), "{normal_texts}");
        assert!(normal_texts.contains("再生中"), "{normal_texts}");
        assert!(fullscreen_height > normal_height);
        assert!(fullscreen_height >= 599.0);
    }

    #[test]
    fn video_rotation_cycles_and_draws_the_frame_rotated() {
        fn find_texture_mesh(
            shape: &egui::epaint::Shape,
            id: egui::TextureId,
        ) -> Option<&egui::Mesh> {
            match shape {
                egui::epaint::Shape::Mesh(mesh) if mesh.texture_id == id => Some(mesh),
                egui::epaint::Shape::Vec(shapes) => {
                    shapes.iter().find_map(|shape| find_texture_mesh(shape, id))
                }
                _ => None,
            }
        }

        fn collect_texts(shape: &egui::epaint::Shape, texts: &mut Vec<String>) {
            match shape {
                egui::epaint::Shape::Text(text) => texts.push(text.galley.text().to_owned()),
                egui::epaint::Shape::Vec(shapes) => {
                    for shape in shapes {
                        collect_texts(shape, texts);
                    }
                }
                _ => {}
            }
        }

        let ctx = egui::Context::default();
        theme::install_fonts(&ctx);
        let p = Palette::new(ThemeName::Mint);
        let texture = ctx.load_texture(
            "viewer-rotated-video",
            egui::ColorImage::from_rgba_unmultiplied([2, 1], &[255, 0, 0, 255, 0, 255, 0, 255]),
            egui::TextureOptions::LINEAR,
        );
        let texture_id = texture.id();
        let mut viewer = viewer_for_scroll_test(0.0, 0.0);
        viewer.name = "rotated.mp4".to_owned();
        viewer.content = ViewerContent::Video(ViewerVideo {
            info: crate::video::VideoInfo {
                width: 1920,
                height: 1080,
                duration: Some(Duration::from_secs(100)),
                has_audio: true,
                format: "MP4".to_owned(),
                size: 0,
            },
            texture: Some(texture),
            position: Duration::from_secs(10),
            paused: false,
            finished: false,
            scrub: None,
        });
        viewer.rotate_image(true);
        assert_eq!(viewer.image_rotation, 1);
        let mut action = None;
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 700.0))),
            ..Default::default()
        };
        let output = ctx.run_ui(raw, |ui| {
            draw_viewer(ui, &p, &mut viewer, &mut action, false);
        });
        let mesh = output
            .shapes
            .iter()
            .find_map(|clipped| find_texture_mesh(&clipped.shape, texture_id))
            .expect("the rotated video frame should be drawn");
        let min_x = mesh
            .vertices
            .iter()
            .map(|vertex| vertex.pos.x)
            .fold(f32::INFINITY, f32::min);
        let max_x = mesh
            .vertices
            .iter()
            .map(|vertex| vertex.pos.x)
            .fold(f32::NEG_INFINITY, f32::max);
        let min_y = mesh
            .vertices
            .iter()
            .map(|vertex| vertex.pos.y)
            .fold(f32::INFINITY, f32::min);
        let max_y = mesh
            .vertices
            .iter()
            .map(|vertex| vertex.pos.y)
            .fold(f32::NEG_INFINITY, f32::max);
        let width = max_x - min_x;
        let height = max_y - min_y;
        assert!(
            (height / width - 1280.0 / 720.0).abs() < 0.01,
            "a 16:9 video rotated 90 degrees should be 9:16"
        );
        let uv_at = |x: f32, y: f32| -> Pos2 {
            mesh.vertices
                .iter()
                .find(|vertex| (vertex.pos.x - x).abs() < 0.01 && (vertex.pos.y - y).abs() < 0.01)
                .expect("mesh should have a vertex at each corner")
                .uv
        };
        assert_eq!(uv_at(min_x, min_y), Pos2::new(0.0, 1.0));
        assert_eq!(uv_at(max_x, min_y), Pos2::new(0.0, 0.0));
        assert_eq!(uv_at(max_x, max_y), Pos2::new(1.0, 0.0));
        assert_eq!(uv_at(min_x, max_y), Pos2::new(1.0, 1.0));
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            collect_texts(&clipped.shape, &mut texts);
        }
        let drawn = texts.join("\n");
        assert!(drawn.contains("回転 90°"), "drawn: {drawn}");
        assert!(drawn.contains("R / Shift+R: 回転"), "drawn: {drawn}");
        output.drop_without_applying_deltas();

        viewer.rotate_image(false);
        assert_eq!(viewer.image_rotation, 0);
        viewer.rotate_image(false);
        assert_eq!(viewer.image_rotation, 3);
        viewer.rotate_image(true);
        assert_eq!(viewer.image_rotation, 0);
    }

    #[test]
    fn viewer_fullscreen_uses_all_available_height() {
        assert_eq!(viewer_content_height(900.0, true), 900.0);
        assert_eq!(viewer_content_height(900.0, false), 814.0);
        assert_eq!(viewer_content_height(20.0, true), 100.0);
        assert_eq!(viewer_content_height(120.0, false), 100.0);
    }

    #[test]
    fn exif_panel_shows_fields_and_empty_state() {
        use crate::fs::ExifField;

        fn collect_texts(shape: &egui::epaint::Shape, texts: &mut Vec<String>) {
            match shape {
                egui::epaint::Shape::Text(text) => texts.push(text.galley.text().to_owned()),
                egui::epaint::Shape::Vec(shapes) => {
                    for shape in shapes {
                        collect_texts(shape, texts);
                    }
                }
                _ => {}
            }
        }
        fn rendered(exif: ImageExif) -> Vec<String> {
            let ctx = egui::Context::default();
            theme::install_fonts(&ctx);
            let p = Palette::new(ThemeName::Mint);
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(620.0, 400.0))),
                ..Default::default()
            };
            let output = ctx.run_ui(raw, |ui| draw_exif_panel(ui, &p, &exif, 200.0));
            let mut texts = Vec::new();
            for clipped in &output.shapes {
                collect_texts(&clipped.shape, &mut texts);
            }
            output.drop_without_applying_deltas();
            texts
        }

        let texts = rendered(ImageExif {
            fields: vec![
                ExifField {
                    label: "メーカー",
                    value: "Spearmint Camera Co.".to_owned(),
                },
                ExifField {
                    label: "ISO感度",
                    value: "200".to_owned(),
                },
            ],
            error: None,
        });
        assert!(texts.iter().any(|text| text == "EXIF 情報（2 項目）"));
        assert!(texts.iter().any(|text| text == "メーカー:"));
        assert!(texts.iter().any(|text| text == "Spearmint Camera Co."));
        assert!(texts.iter().any(|text| text == "ISO感度:"));
        assert!(texts.iter().any(|text| text == "200"));

        let empty = rendered(ImageExif::default());
        assert!(empty
            .iter()
            .any(|text| text == "この画像には EXIF 情報がありません。"));
    }

    #[test]
    fn network_menu_actions_are_targeted() {
        assert_eq!(MenuKind::Network.title(), "ネットワークへ移動");
        assert_eq!(
            Modal::Menu(MenuModal::new(MenuKind::Network, Vec::new(), Side::Left)).title(),
            "ネットワークへ移動"
        );
        assert_eq!(
            menu_target_action(&MenuTarget::ConnectNetwork, Side::Left),
            ModalAction::OpenNetworkConnect
        );
        assert_eq!(
            menu_target_action(&MenuTarget::ConnectRemote, Side::Right),
            ModalAction::OpenRemoteConnect
        );
        assert_eq!(
            menu_target_action(
                &MenuTarget::SavedNetwork("smb://nas/share".to_owned()),
                Side::Left,
            ),
            ModalAction::ConnectNetworkTarget("smb://nas/share".to_owned())
        );
        assert_eq!(
            menu_target_action(
                &MenuTarget::SavedRemote("alice@server:/srv".to_owned()),
                Side::Right,
            ),
            ModalAction::ConnectRemoteTarget("alice@server:/srv".to_owned())
        );
        assert_eq!(
            Modal::RemoteConnect {
                input: String::new(),
                error: None,
                focus: true,
            }
            .title(),
            "SSH / SCP に接続"
        );
        let path = PathBuf::from("/Volumes/share");
        assert_eq!(
            menu_target_action(&MenuTarget::Location(path.clone()), Side::Right),
            ModalAction::GotoLocation(path, Side::Right)
        );
    }

    #[test]
    fn saved_remote_targets_are_normalized_deduplicated_promoted_and_limited() {
        assert_eq!(
            normalize_saved_remote_targets(vec![
                " alice@host:/srv ".to_owned(),
                "ssh://alice@host/srv".to_owned(),
                "bad host:/srv".to_owned(),
                "bob@host".to_owned(),
                "bob@host:".to_owned(),
                "line\nbreak".to_owned(),
            ]),
            vec!["alice@host:/srv", "bob@host"]
        );

        let mut targets = Vec::new();
        assert!(push_saved_remote_target(&mut targets, " alice@host:/srv "));
        assert!(push_saved_remote_target(&mut targets, "bob@host"));
        assert!(push_saved_remote_target(&mut targets, "alice@host:/srv"));
        assert_eq!(targets, vec!["alice@host:/srv", "bob@host"]);
        assert!(!push_saved_remote_target(&mut targets, "alice@host:/srv"));
        assert!(push_saved_remote_target(
            &mut targets,
            "ssh://alice@host/srv"
        ));
        assert_eq!(targets, vec!["ssh://alice@host/srv", "bob@host"]);
        assert!(!push_saved_remote_target(&mut targets, "bad host:/srv"));
        assert!(!push_saved_remote_target(&mut targets, ""));
        assert_eq!(targets, vec!["ssh://alice@host/srv", "bob@host"]);

        for index in 0..20 {
            assert!(push_saved_remote_target(
                &mut targets,
                &format!("user@host{index}:/srv")
            ));
        }
        assert_eq!(targets.len(), SAVED_TARGET_LIMIT);
        assert_eq!(targets.first().unwrap(), "user@host19:/srv");
        assert_eq!(targets.last().unwrap(), "user@host4:/srv");
    }

    #[test]
    fn saved_network_targets_skip_credentials_and_fill_the_menu() {
        let remote_targets = vec![
            " alice@server:/srv ".to_owned(),
            "bad host:/srv".to_owned(),
            "bob@server".to_owned(),
        ];
        let network_targets = vec![
            " smb://nas/share ".to_owned(),
            "smb://nas/share".to_owned(),
            "smb://user:secret@nas/private".to_owned(),
            "smb://nas/other".to_owned(),
            "bad\npath".to_owned(),
        ];
        assert_eq!(
            normalize_saved_network_targets(network_targets.clone()),
            vec!["smb://nas/share", "smb://nas/other"]
        );

        let entries = saved_network_menu_entries(&remote_targets, &network_targets);
        let labels: Vec<&str> = entries.iter().map(|entry| entry.label.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                "alice@server:/srv",
                "bob@server",
                "smb://nas/share",
                "smb://nas/other",
            ]
        );
        assert_eq!(entries[0].hint, "保存した SSH / SCP 接続先");
        assert_eq!(
            entries[0].target,
            MenuTarget::SavedRemote("alice@server:/srv".to_owned())
        );
        assert_eq!(entries[2].hint, "保存したネットワーク接続先");
        assert_eq!(
            entries[2].target,
            MenuTarget::SavedNetwork("smb://nas/share".to_owned())
        );

        let mut targets = Vec::new();
        assert!(push_saved_network_target(&mut targets, " smb://nas/share "));
        assert!(push_saved_network_target(&mut targets, "smb://nas/other"));
        assert!(push_saved_network_target(&mut targets, "smb://nas/share"));
        assert_eq!(targets, vec!["smb://nas/share", "smb://nas/other"]);
        assert!(!push_saved_network_target(&mut targets, "smb://nas/share"));
        assert!(!push_saved_network_target(
            &mut targets,
            "smb://user:secret@nas/private"
        ));
        assert!(!push_saved_network_target(&mut targets, ""));
        for index in 0..20 {
            assert!(push_saved_network_target(
                &mut targets,
                &format!("smb://nas{index}/share")
            ));
        }
        assert_eq!(targets.len(), SAVED_TARGET_LIMIT);
        assert_eq!(targets.first().unwrap(), "smb://nas19/share");
        assert_eq!(targets.last().unwrap(), "smb://nas4/share");
    }

    #[test]
    fn external_open_shortcut_accepts_ctrl_and_command_enter() {
        fn consumed(modifiers: Modifiers) -> bool {
            let ctx = egui::Context::default();
            let mut raw = egui::RawInput::default();
            raw.events.push(egui::Event::Key {
                key: Key::Enter,
                physical_key: Some(Key::Enter),
                pressed: true,
                repeat: false,
                modifiers,
            });
            let mut consumed = false;
            let output = ctx.run_ui(raw, |ui| {
                consumed |= consume_external_open_shortcut(ui.ctx());
            });
            output.drop_without_applying_deltas();
            consumed
        }
        assert!(consumed(Modifiers::COMMAND));
        assert!(consumed(Modifiers::CTRL));
        assert!(!consumed(Modifiers::NONE));
        assert!(!consumed(Modifiers::SHIFT));
    }

    #[test]
    fn favorite_reordering_swaps_entries_and_stops_at_edges() {
        let entry = |label: &str, path: &str| JumpEntry {
            label: label.to_owned(),
            path: path.to_owned(),
        };
        let mut entries = vec![entry("A", "/a"), entry("B", "/b"), entry("C", "/c")];
        assert_eq!(swap_favorite_entry(&mut entries, 1, 1), Some(2));
        let labels: Vec<&str> = entries.iter().map(|entry| entry.label.as_str()).collect();
        assert_eq!(labels, vec!["A", "C", "B"]);
        assert_eq!(swap_favorite_entry(&mut entries, 1, -1), Some(0));
        let labels: Vec<&str> = entries.iter().map(|entry| entry.label.as_str()).collect();
        assert_eq!(labels, vec!["C", "A", "B"]);
        assert_eq!(swap_favorite_entry(&mut entries, 0, -1), None);
        assert_eq!(swap_favorite_entry(&mut entries, 2, 1), None);
        assert_eq!(swap_favorite_entry(&mut entries, 1, 0), None);
    }

    #[test]
    fn help_shortcut_accepts_question_mark_variants() {
        fn consumed(events: Vec<egui::Event>) -> bool {
            let ctx = egui::Context::default();
            let raw = egui::RawInput {
                events,
                ..Default::default()
            };
            let mut consumed = false;
            let output = ctx.run_ui(raw, |ui| {
                consumed |= consume_help_shortcut(ui.ctx());
            });
            output.drop_without_applying_deltas();
            consumed
        }
        fn key(key: Key, modifiers: Modifiers) -> egui::Event {
            egui::Event::Key {
                key,
                physical_key: Some(key),
                pressed: true,
                repeat: false,
                modifiers,
            }
        }
        assert!(consumed(vec![key(Key::Slash, Modifiers::SHIFT)]));
        assert!(consumed(vec![key(Key::Questionmark, Modifiers::NONE)]));
        assert!(consumed(vec![egui::Event::Text("?".to_owned())]));
        assert!(!consumed(vec![key(Key::Slash, Modifiers::NONE)]));
    }

    #[test]
    fn search_shortcut_accepts_slash_key_and_text() {
        fn consumed(events: Vec<egui::Event>) -> bool {
            let ctx = egui::Context::default();
            let raw = egui::RawInput {
                events,
                ..Default::default()
            };
            let mut consumed = false;
            let output = ctx.run_ui(raw, |ui| {
                consumed |= consume_search_shortcut(ui.ctx());
            });
            output.drop_without_applying_deltas();
            consumed
        }
        fn key(key: Key, modifiers: Modifiers) -> egui::Event {
            egui::Event::Key {
                key,
                physical_key: Some(key),
                pressed: true,
                repeat: false,
                modifiers,
            }
        }
        assert!(consumed(vec![key(Key::Slash, Modifiers::NONE)]));
        assert!(consumed(vec![egui::Event::Text("/".to_owned())]));
        assert!(!consumed(vec![key(Key::F, Modifiers::NONE)]));
        assert!(!consumed(vec![key(Key::Slash, Modifiers::SHIFT)]));
        assert!(!consumed(vec![key(Key::Slash, Modifiers::ALT)]));
    }

    #[test]
    fn clipboard_paths_use_the_pane_and_current_item() {
        let mut pane = Pane::new(PathBuf::from("/tmp/left"), SortSpec::default());
        assert_eq!(pane_path_for_clipboard(&pane), "/tmp/left");
        let file = test_entry("a.txt", EntryKind::File, "/tmp/left/a.txt");
        let dir = test_entry("sub", EntryKind::Directory, "/tmp/left/sub");
        pane.rows = vec![
            Entry::parent_row(Path::new("/tmp")),
            file.clone(),
            dir.clone(),
        ];
        pane.cursor = 0;
        assert_eq!(current_file_path_for_clipboard(&pane), None);
        pane.cursor = 1;
        assert_eq!(
            current_file_path_for_clipboard(&pane),
            Some("/tmp/left/a.txt".to_owned())
        );
        pane.cursor = 2;
        assert_eq!(
            current_file_path_for_clipboard(&pane),
            Some("/tmp/left/sub".to_owned())
        );
        pane.marked.insert(PathBuf::from("/tmp/left/other.txt"));
        assert_eq!(
            current_file_path_for_clipboard(&pane),
            Some("/tmp/left/sub".to_owned())
        );
    }

    #[test]
    fn clipboard_paths_show_remote_locations_not_encoded_virtual_paths() {
        let mut pane = Pane::new(PathBuf::from("/tmp/left"), SortSpec::default());
        pane.path = remote::encode(&remote::parse_target("alice@example.com:/srv/").unwrap());
        assert_eq!(pane_path_for_clipboard(&pane), "alice@example.com:/srv");
        assert_eq!(archive::location_name(&pane.path), "srv");
        let file_path = remote::encode(
            &remote::parse_target("alice@example.com:/srv/report final.txt").unwrap(),
        );
        pane.rows = vec![
            Entry::parent_row(&pane.path),
            test_entry(
                "report final.txt",
                EntryKind::File,
                file_path.to_str().unwrap(),
            ),
        ];
        pane.cursor = 1;
        assert_eq!(
            current_file_path_for_clipboard(&pane),
            Some("alice@example.com:/srv/report final.txt".to_owned())
        );
        assert_eq!(archive::location_name(&file_path), "report final.txt");
    }

    #[test]
    fn remote_transfer_direction_only_pairs_a_remote_with_a_local_side() {
        use remote::Direction::{Download, Upload};
        let local = PathBuf::from("/tmp/local");
        let remote_a = remote::encode(&remote::parse_target("alice@example.com:/srv/a").unwrap());
        let remote_b = remote::encode(&remote::parse_target("alice@example.com:/srv/b").unwrap());
        assert_eq!(
            remote_transfer_direction(std::slice::from_ref(&local), &remote_a),
            Ok(Some(Upload))
        );
        assert_eq!(
            remote_transfer_direction(std::slice::from_ref(&remote_a), &local),
            Ok(Some(Download))
        );
        assert_eq!(
            remote_transfer_direction(std::slice::from_ref(&local), &local),
            Ok(None)
        );
        assert!(remote_transfer_direction(std::slice::from_ref(&remote_a), &remote_b).is_err());
        assert!(remote_transfer_direction(&[remote_a, local.clone()], &local).is_err());
    }

    #[test]
    fn remote_history_is_persisted_but_ephemeral_remote_paths_are_not() {
        let local = "/tmp/local".to_owned();
        let remote = remote::encode(&remote::parse_target("alice@example.com:/srv/a").unwrap());
        let origin =
            remote::encode(&remote::parse_target("alice@example.com:/srv/sample.rar").unwrap());
        let virtual_archive =
            archive::remote_archive_root(Path::new("/tmp/cache/item.rar"), &origin).unwrap();
        let webdav = fs::webdav_mount_root().join("session").join("shared");
        let invalid_remote = PathBuf::from("spearmint-remote://not-valid");
        let paths = vec![
            PathBuf::from(&local),
            remote.clone(),
            virtual_archive.clone(),
            webdav.clone(),
            invalid_remote.clone(),
        ];
        let persisted = vec![local.clone(), remote.to_string_lossy().into_owned()];
        assert_eq!(paths_to_config(&paths), persisted);
        let serialized = paths
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            paths_from_config(&serialized),
            vec![PathBuf::from(&local), remote.clone()]
        );
        assert_eq!(
            history_from_config(&serialized),
            vec![PathBuf::from(&local), remote.clone()]
        );
        assert!(history_from_config(&[invalid_remote.to_string_lossy().into_owned()]).is_empty());
        assert!(archive::is_remote_backed(&virtual_archive));
        assert!(fs::is_webdav_mount_path(&webdav));
        assert_eq!(
            initial_path(webdav.to_str(), Path::new("/tmp/home")),
            PathBuf::from("/tmp/home")
        );
    }

    #[test]
    fn restored_remote_history_is_offered_in_history_menu() {
        let local = PathBuf::from("/tmp/local");
        let remote = remote::encode(&remote::parse_target("alice@example.com:/srv/www").unwrap());
        let values = [
            local.to_string_lossy().into_owned(),
            remote.to_string_lossy().into_owned(),
        ];
        let mut pane = Pane::new(local.clone(), SortSpec::default());
        pane.history = history_from_config(&values);
        pane.note_visit(&local);
        assert!(pane.has_history());
        let entries = history_menu_entries(&pane);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].label, "www");
        assert_eq!(entries[0].hint, "alice@example.com:/srv/www");
        assert_eq!(entries[0].target, MenuTarget::Location(remote.clone()));
        match menu_target_action(&entries[0].target, Side::Right) {
            ModalAction::GotoLocation(path, side) => {
                assert_eq!(path, remote);
                assert_eq!(side, Side::Right);
            }
            other => panic!("unexpected history action: {other:?}"),
        }
    }

    #[test]
    fn size_formatting_is_stable() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(999), "999 B");
        assert_eq!(format_size(1024), "1.0 KB");
        assert_eq!(format_size(5 * 1024 * 1024), "5.0 MB");
    }
}
