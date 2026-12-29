//! Native owner-data Win32 controls: no GPU context, texture atlas or per-row widgets.
#![allow(unsafe_op_in_unsafe_fn)]
use crate::{
    cache,
    engine::{
        EntryKind, InteractiveSearch, RowOrder, SearchEngine, SearchMode, SearchOptions,
        SearchStop, SortField,
    },
    indexer,
    model::Index,
    platform::{self, Shell, ShellEvent},
    settings::Settings,
    updater,
};
use chrono::{DateTime, Local};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    hash::{Hash, Hasher},
    mem::{size_of, zeroed},
    ops::Range,
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    rc::Rc,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, Sender, SyncSender},
    },
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::{Dwm::*, Gdi::*},
    Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, MoveFileW},
    System::{
        Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
        LibraryLoader::GetModuleHandleW,
        Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
            THREAD_PRIORITY_BELOW_NORMAL,
        },
    },
    UI::{Controls::*, HiDpi::*, Input::KeyboardAndMouse::*, Shell::*, WindowsAndMessaging::*},
};

#[path = "panels.rs"]
mod panels;
#[path = "preview.rs"]
mod preview;
#[path = "row_bitmap.rs"]
mod row_bitmap;
#[path = "search_chrome.rs"]
mod search_chrome;
#[path = "text_metrics.rs"]
mod text_metrics;
#[path = "window_layout.rs"]
mod window_layout;

// Keep existing window/mutex identifiers compatible with earlier releases.
const CLASS: &str = "QuickFind.MainWindow";
const SETTINGS_CLASS: &str = "QuickFind.SettingsWindow";
const WORK: u32 = WM_APP + 30;
const SHELL_EVENT: u32 = WM_APP + 31;
const HEADER_CHANGED: u32 = WM_APP + 32;
const WATCH_WORK: u32 = WM_APP + 33;
const ACCESSIBILITY_CHANGED: u32 = WM_APP + 34;
const LOCAL_FILES_CHANGED: u32 = WM_APP + 35;
const SAVE_TIMER: usize = 1;
const CHANGE_TIMER: usize = 2;
const CACHE_TIMER: usize = 3;
const STARTUP_SYNC_TIMER: usize = 4;
const ACCESSIBILITY_TIMER: usize = 5;
const RELEASE_TIMER: usize = 6;
const RESIDENT_TIMER: usize = 7;
const IDLE_TIMER: usize = 8;
const CALENDAR_TIMER: usize = 9;
const DOWNLOAD_RETRY_TIMER: usize = 10;
const QUERY: usize = 100;
const REGEX: usize = 101;
const PATH: usize = 102;
const CASE: usize = 103;
const KIND: usize = 104;
const REFRESH: usize = 105;
const SETTINGS: usize = 106;
const FAST: usize = 107;
const RESULTS: usize = 108;
const INDEX_MENU: usize = 109;
const STATUS: usize = 110;
const CLEAR_QUERY: usize = 111;
const SAVE_SETTINGS: usize = 200;
const HOTKEY_EDIT: usize = 201;
const ROOTS_EDIT: usize = 202;
const FONT_EDIT: usize = 203;
const AUTO_FAST: usize = 204;
const ADD_ROOT: usize = 205;
const REMOVE_ROOT: usize = 206;
const QUERY_FRAME: usize = 207;
const EXCLUDED_EDIT: usize = 220;
const ADD_EXCLUDED: usize = 221;
const REMOVE_EXCLUDED: usize = 222;
const CHECK_RELEASE: usize = 230;
const AUTO_RELEASE: usize = 224;
const RELEASE_STATUS: usize = 225;
const INSTALL_INDEXER: usize = 231;
// GDI colors are BGR. Names and the active sort stand out from file metadata.
const BG: u32 = 0x001f1916;
const INPUT_BG: u32 = 0x001e1713;
const FG: u32 = 0x00f8f4ef;
const MUTED: u32 = 0x00c7b7ad;
const ACCENT: u32 = 0x00ffb58b;
const EDGE: u32 = 0x004f423a;
const STRIPE: u32 = 0x00241d19;
const SELECTION: u32 = 0x005a3b25;
const HOVER: u32 = 0x004a3c31;
const ERROR_TEXT: u32 = 0x009fa1ff;
const COLUMNS: [&str; 5] = ["이름", "폴더 경로", "크기", "생성일", "수정일"];
const SS_OWNERDRAW: u32 = 0x0d;
const SS_NOTIFY: u32 = 0x100;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
fn cache_path() -> PathBuf {
    platform::local_data_dir().join("index.bin")
}
fn normalized(path: &Path) -> String {
    path.to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_lowercase()
}

enum CachedSnapshot {
    Local(Arc<SearchEngine>, bool),
    Resident {
        checkpoint: u128,
        request_id: u128,
        delta_stamp: Option<std::time::SystemTime>,
        engine: Arc<SearchEngine>,
    },
    Waiting,
}

impl CachedSnapshot {
    fn open(roots: &[PathBuf], exclusions: &[PathBuf]) -> Option<Self> {
        if crate::resident::configured() {
            if let Some((directory, manifest)) =
                crate::resident::manifest().filter(|(_, m)| m.matches(roots, exclusions))
            {
                if let Ok(view) = crate::resident::load_view(&directory, &manifest, None) {
                    return Some(Self::Resident {
                        checkpoint: manifest.content_checkpoint(),
                        request_id: view.request_id,
                        delta_stamp: view.delta_stamp,
                        engine: Arc::new(SearchEngine::new(Arc::new(view.index))),
                    });
                }
            }
            return Some(match cache::load(&cache_path(), roots) {
                Ok(mut index) => {
                    crate::exclusions::FolderExclusions::new(exclusions).apply(&mut index);
                    Self::Local(Arc::new(SearchEngine::new(Arc::new(index))), false)
                }
                Err(_) => Self::Waiting,
            });
        }
        cache::load_with_exclusions(&cache_path(), roots, exclusions)
            .ok()
            .map(|index| Self::Local(Arc::new(SearchEngine::new(Arc::new(index))), true))
    }

    fn into_event(self, generation: u64) -> AppEvent {
        match self {
            Self::Local(engine, cached) => AppEvent::Ready {
                generation,
                engine,
                cached,
            },
            Self::Resident {
                checkpoint,
                request_id,
                delta_stamp,
                engine,
            } => AppEvent::ResidentLoaded {
                generation,
                checkpoint,
                request_id,
                delta_stamp,
                downloads: None,
                result: Ok(ResidentView {
                    service: engine.index().clone(),
                    live_revision: 0,
                    engine,
                }),
            },
            Self::Waiting => AppEvent::ResidentWaiting { generation },
        }
    }
}

struct ResidentView {
    service: Arc<Index>,
    live_revision: u64,
    engine: Arc<SearchEngine>,
}

enum AppEvent {
    Preview(Arc<AtomicBool>, preview::Content),
    ResidentWaiting {
        generation: u64,
    },
    ResidentLoaded {
        generation: u64,
        checkpoint: u128,
        request_id: u128,
        delta_stamp: Option<std::time::SystemTime>,
        downloads: Option<Arc<crate::downloads::Listing>>,
        result: Result<ResidentView, String>,
    },
    ResidentInstalled(Result<(), String>),
    ResidentUpgraded(Result<(), String>),
    Ready {
        generation: u64,
        engine: Arc<SearchEngine>,
        cached: bool,
    },
    Failed {
        generation: u64,
        error: String,
    },
    Search {
        sequence: u64,
        revision: u64,
        result: Result<(RowOrder, f64), String>,
        restore: Option<ViewPosition>,
    },
    Updated {
        generation: u64,
        revision: u64,
        result: Result<Arc<SearchEngine>, String>,
        changed: bool,
        failed_refresh: bool,
    },
    UpdateProgress {
        generation: u64,
        revision: u64,
        entries: usize,
    },
    Prepared(Box<PreparedUpdate>),
    IconReady {
        key: String,
        icon: i32,
        images: isize,
    },
    Deleted {
        paths: Vec<String>,
        result: Result<bool, String>,
    },
    Pasted(crate::file_clipboard::PasteResult),
    ReleaseChecked {
        manual: bool,
        result: Result<Option<updater::Release>, String>,
    },
    ReleaseDownloaded(Result<updater::StagedUpdate, String>),
    Error(String),
}
struct SearchRequest {
    token: u64,
    sequence: u64,
    revision: u64,
    engine: Arc<SearchEngine>,
    query: String,
    options: SearchOptions,
    restore: Option<SavedView>,
}

fn search_worker(
    settings: Settings,
    cache_ready: Sender<Option<CachedSnapshot>>,
    window_ready: Receiver<EventSender>,
    requests: Receiver<Option<SearchRequest>>,
    latest: Arc<AtomicU64>,
) {
    // Read the snapshot in parallel with window creation for either a saved
    // search or an empty list. A new edit cancels any stale opening result.
    let snapshot = CachedSnapshot::open(&settings.roots, &settings.excluded_folders);
    let engine = match &snapshot {
        Some(CachedSnapshot::Local(engine, _) | CachedSnapshot::Resident { engine, .. }) => {
            Some(engine.clone())
        }
        _ => None,
    };
    if cache_ready.send(snapshot).is_err() {
        return;
    }
    let mut session = InteractiveSearch::default();
    let options = SearchOptions {
        mode: input_mode(&settings.query, settings.mode == SearchMode::Regex),
        ..options_from_settings(&settings)
    };
    // Build the actual saved result while Windows constructs the first window.
    // Keep only a weak identity so a replaced index can be retired immediately.
    let mut opening = engine.map(|engine| {
        let result = session.search(
            &engine,
            &settings.query,
            &options,
            SearchStop::new(&latest, 0),
        );
        (Arc::downgrade(&engine), result)
    });
    let Ok(events) = window_ready.recv() else {
        return;
    };
    while let Ok(mut request) = requests.recv() {
        while let Ok(newest) = requests.try_recv() {
            request = newest;
        }
        let Some(request) = request else {
            opening = None;
            session = InteractiveSearch::default();
            continue;
        };
        let stop = SearchStop::new(&latest, request.token);
        let ready = opening.take().filter(|(engine, _)| {
            request.token == 0
                && engine.ptr_eq(&Arc::downgrade(&request.engine))
                && settings.query == request.query
                && options == request.options
        });
        let result = match ready {
            Some((_, result)) => result,
            None => session.search(&request.engine, &request.query, &request.options, stop),
        };
        if stop.stopped() {
            continue;
        }
        let restore = result.as_ref().ok().and_then(|(rows, _)| {
            request
                .restore
                .as_ref()
                .map(|view| view.locate(&request.engine, rows))
        });
        events.send(AppEvent::Search {
            sequence: request.sequence,
            revision: request.revision,
            result,
            restore,
        });
    }
}

fn input_mode(query: &str, regex: bool) -> SearchMode {
    if regex {
        SearchMode::Regex
    } else if query.contains(['*', '?']) {
        SearchMode::Wildcard
    } else {
        SearchMode::Plain
    }
}

fn options_from_settings(settings: &Settings) -> SearchOptions {
    SearchOptions {
        mode: settings.mode,
        match_path: settings.match_path,
        case_sensitive: settings.case_sensitive,
        kind: settings.kind,
        sort: settings.sort,
        descending: settings.descending,
    }
}
struct PrepareRequest {
    downloads: Option<Arc<crate::downloads::Listing>>,
    generation: u64,
    search: SearchRequest,
    previous: Option<(Arc<SearchEngine>, RowOrder)>,
}
struct PreparedUpdate {
    source: Arc<SearchEngine>,
    downloads: Option<Arc<crate::downloads::Listing>>,
    generation: u64,
    revision: u64,
    sequence: u64,
    engine: Arc<SearchEngine>,
    result: Result<(RowOrder, f64), String>,
    view: Option<SavedView>,
    restore: Option<ViewPosition>,
}
#[derive(Clone, PartialEq, Eq)]
struct RowTarget {
    name: String,
    parent: String,
}
#[derive(Clone)]
struct SavedView {
    top: usize,
    row_height: i32,
    selected: Option<RowTarget>,
    selection: Arc<[u128]>,
    selection_parents: Arc<[String]>,
    selection_mark: Option<RowTarget>,
    anchor: Option<RowTarget>,
    settings: Settings,
}
struct ViewPosition {
    top: usize,
    row_height: i32,
    selected: Option<usize>,
    selection: Vec<usize>,
    selection_mark: Option<usize>,
}
// Selection fingerprints avoid retaining a second full index or millions of
// path Strings during a refresh. They are UI identities, never file targets.
fn selection_identity(parent: &str, name: &str) -> u128 {
    let mut a = std::hash::DefaultHasher::new();
    (0u8, parent, name).hash(&mut a);
    let mut b = std::hash::DefaultHasher::new();
    (1u8, parent, name).hash(&mut b);
    (u128::from(a.finish()) << 64) | u128::from(b.finish())
}
const MAX_FROZEN_COPY_PATHS: usize = 256;
const MAX_FROZEN_COPY_BYTES: usize = 512 * 1024;
struct FrozenCopies {
    paths: HashMap<usize, CachedRow>,
    bytes: usize,
}
impl Default for FrozenCopies {
    fn default() -> Self {
        Self {
            paths: HashMap::new(),
            bytes: 128 * 1024,
        }
    }
}
impl FrozenCopies {
    fn insert(&mut self, item: usize, row: CachedRow) -> bool {
        if self.paths.contains_key(&item) {
            return true;
        }
        if self.paths.len() >= MAX_FROZEN_COPY_PATHS
            || self.bytes.saturating_add(row.byte_len()) > MAX_FROZEN_COPY_BYTES
        {
            return false;
        }
        self.bytes += row.byte_len();
        self.paths.insert(item, row);
        true
    }
}
#[derive(Default)]
struct CachedRow {
    text: [String; 5],
    icon: i32,
    path: String,
    is_dir: bool,
}
// Painting, label tips and native text requests share the same UTF-16 cells.
struct DisplayRow {
    item: usize,
    source_row: Option<u32>,
    epoch: u64,
    frozen: bool,
    text: [Vec<u16>; 5],
    matches: [Vec<Range<usize>>; 2],
    labels: [RefCell<Option<CellTextLayout>>; 5],
    image: RefCell<Option<row_bitmap::CachedLine>>,
    icon: RowIcon,
}
type Viewport = [Option<Rc<DisplayRow>>; 128];
const VIEWPORT_CACHE_BYTES: usize = 8 * 1024 * 1024;
struct SavedViewport {
    order: Option<crate::engine::WeakOrder>,
    query: String,
    options: SearchOptions,
    cells: Viewport,
    bytes: usize,
}
impl DisplayRow {
    fn allocated_bytes(&self) -> usize {
        let icon = match &self.icon {
            RowIcon::Shell(s) => s.capacity(),
            RowIcon::Frozen(_) => 0,
        };
        size_of::<Self>()
            + self
                .image
                .borrow()
                .as_ref()
                .map_or(0, row_bitmap::CachedLine::bytes)
            + icon
            + self.text.iter().map(|s| s.capacity() * 2).sum::<usize>()
            + self
                .matches
                .iter()
                .map(|v| v.capacity() * size_of::<Range<usize>>())
                .sum::<usize>()
            + self
                .labels
                .iter()
                .filter_map(|l| {
                    l.borrow().as_ref().map(|l| {
                        l.shortened.as_deref().map_or(0, std::mem::size_of_val)
                            + std::mem::size_of_val(&*l.highlights)
                    })
                })
                .sum::<usize>()
    }
}
#[derive(Clone)]
struct CellTextLayout {
    font: HFONT,
    dpi: u32,
    width: i32,
    shortened: Option<Box<[u16]>>,
    highlights: Box<[Range<i32>]>,
    x_offset: i32,
}
const LABEL_FLAGS: u32 = DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX;
impl CellTextLayout {
    unsafe fn measure(
        dc: HDC,
        label: RECT,
        original: &[u16],
        matches: &[Range<usize>],
        font: HFONT,
        dpi: u32,
        align_right: bool,
    ) -> Self {
        let width = label.right - label.left;
        let mut size = SIZE::default();
        GetTextExtentPoint32W(dc, original.as_ptr(), original.len() as i32, &mut size);
        let mut visible = original.len();
        let shortened = if size.cx > width {
            // Keep Windows' ellipsis rules for complex text and very narrow columns.
            let mut rendered = Vec::with_capacity(original.len() + 5);
            rendered.extend_from_slice(original);
            rendered.resize(original.len() + 5, 0);
            let mut rect = label;
            DrawTextExW(
                dc,
                rendered.as_mut_ptr(),
                original.len() as i32,
                &mut rect,
                LABEL_FLAGS | DT_MODIFYSTRING | DT_CALCRECT,
                null_mut(),
            );
            let length = rendered
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(original.len());
            rendered.truncate(length);
            visible = original
                .iter()
                .zip(&rendered)
                .take_while(|(a, b)| a == b)
                .count();
            if rendered.ends_with(&[46, 46, 46]) {
                visible = visible.min(length.saturating_sub(3));
            }
            if align_right {
                GetTextExtentPoint32W(dc, rendered.as_ptr(), length as i32, &mut size);
            }
            Some(rendered.into_boxed_slice())
        } else {
            None
        };
        let mut highlights = Vec::new();
        for span in matches {
            let end = span.end.min(visible);
            if span.start >= end {
                continue;
            }
            let mut start_size = SIZE::default();
            let mut end_size = SIZE::default();
            GetTextExtentPoint32W(dc, original.as_ptr(), span.start as i32, &mut start_size);
            GetTextExtentPoint32W(dc, original.as_ptr(), end as i32, &mut end_size);
            highlights.push(start_size.cx..end_size.cx);
        }
        Self {
            font,
            dpi,
            width,
            shortened,
            highlights: highlights.into_boxed_slice(),
            x_offset: if align_right {
                (width - size.cx).max(0)
            } else {
                0
            },
        }
    }
    unsafe fn paint(&self, dc: HDC, label: RECT, original: &[u16], height: i32) {
        let top = label.top + (label.bottom - label.top - height) / 2;
        let text = self.shortened.as_deref().unwrap_or(original);
        let mut glyphs = [0u16; 512];
        let (text, format) = if text_metrics::glyphs(dc, text, &mut glyphs) {
            (&glyphs[..text.len()], ETO_GLYPH_INDEX)
        } else {
            (text, 0)
        };
        ExtTextOutW(
            dc,
            label.left + self.x_offset,
            top,
            ETO_CLIPPED | format,
            &label,
            text.as_ptr(),
            text.len() as u32,
            null(),
        );
        if self.highlights.is_empty() {
            return;
        }
        SetBkColor(dc, 0x00294959);
        SetTextColor(dc, 0x009ae1ff);
        for span in &self.highlights {
            let highlight = RECT {
                left: label.left + span.start,
                top,
                right: (label.left + span.end).min(label.right),
                bottom: top + height,
            };
            if highlight.right > highlight.left {
                ExtTextOutW(
                    dc,
                    label.left,
                    top,
                    ETO_OPAQUE | ETO_CLIPPED | format,
                    &highlight,
                    text.as_ptr(),
                    text.len() as u32,
                    null(),
                );
            }
        }
    }
}
enum RowIcon {
    Shell(String),
    Frozen(i32),
}
impl RowIcon {
    fn index(&self, icons: &HashMap<String, i32>) -> i32 {
        match self {
            Self::Frozen(icon) => *icon,
            Self::Shell(key) => {
                let fallback = if key == "<folder>" {
                    "<folder>"
                } else {
                    "<file>"
                };
                icons
                    .get(key)
                    .or_else(|| icons.get(fallback))
                    .copied()
                    .unwrap_or(0)
            }
        }
    }
}
impl CachedRow {
    fn byte_len(&self) -> usize {
        self.path.capacity() + self.text.iter().map(String::capacity).sum::<usize>()
    }
    fn capture(index: &Index, row: usize) -> Option<Self> {
        if row >= index.len() {
            return None;
        }
        Some(Self {
            text: row_text(index, row),
            icon: 0,
            path: index.full_path(row),
            is_dir: index.entry(row).is_dir,
        })
    }
}
fn row_text(index: &Index, row: usize) -> [String; 5] {
    let entry = index.entry(row);
    [
        entry.name.to_owned(),
        index.folders.path(entry.parent as usize),
        if entry.is_dir {
            "—".into()
        } else {
            format_size(entry.size)
        },
        format_date(entry.created),
        format_date(entry.modified),
    ]
}
impl SavedView {
    fn same_selection(&self, other: &Self) -> bool {
        self.matches(&other.settings)
            && self.selected == other.selected
            && self.selection == other.selection
            && self.selection_mark == other.selection_mark
    }
    fn matches(&self, settings: &Settings) -> bool {
        let old = &self.settings;
        old.query == settings.query
            && old.mode == settings.mode
            && old.match_path == settings.match_path
            && old.case_sensitive == settings.case_sensitive
            && old.kind == settings.kind
            && old.sort == settings.sort
            && old.descending == settings.descending
    }
    fn locate(&self, engine: &SearchEngine, rows: &RowOrder) -> ViewPosition {
        if rows.len() >= 16_384 && self.selection.len() <= 256 {
            return self.locate_sparse(engine, rows);
        }
        self.locate_by_scan(engine, rows)
    }
    /// A small selection in a large sorted result usually touches only a few
    /// folders. Resolve identities in those folders, then find their ranked
    /// positions with the same comparator that produced this result.
    fn locate_sparse(&self, engine: &SearchEngine, rows: &RowOrder) -> ViewPosition {
        #[derive(Default)]
        struct Targets<'a> {
            anchor: Option<&'a str>,
            focus: Option<&'a str>,
            mark: Option<&'a str>,
            selection_parent: Option<&'a str>,
        }
        let index = engine.index();
        let mut folders = HashMap::<u32, Targets>::new();
        fn resolve<'a>(index: &Index, target: Option<&'a RowTarget>) -> Option<(u32, &'a str)> {
            let target = target?;
            index
                .folders
                .find_path(&target.parent)
                .map(|id| (id, target.name.as_str()))
        }
        if let Some((id, name)) = resolve(index, self.anchor.as_ref()) {
            folders.entry(id).or_default().anchor = Some(name);
        }
        if let Some((id, name)) = resolve(index, self.selected.as_ref()) {
            folders.entry(id).or_default().focus = Some(name);
        }
        if let Some((id, name)) = resolve(index, self.selection_mark.as_ref()) {
            folders.entry(id).or_default().mark = Some(name);
        }
        for parent in self.selection_parents.iter() {
            if let Some(id) = index.folders.find_path(parent) {
                folders.entry(id).or_default().selection_parent = Some(parent);
            }
        }
        let (mut anchor, mut focus, mut mark) = (None, None, None);
        let mut selection = Vec::with_capacity(self.selection.len());
        let first =
            |slot: &mut Option<usize>, pos| *slot = Some(slot.map_or(pos, |old| old.min(pos)));
        index
            .entries
            .visit_folder_rows(index.folders.len(), &folders, |row, entry, targets| {
                let is_anchor = targets.anchor == Some(entry.name);
                let is_focus = targets.focus == Some(entry.name);
                let is_mark = targets.mark == Some(entry.name);
                let is_selected = targets.selection_parent.is_some_and(|parent| {
                    self.selection
                        .binary_search(&selection_identity(parent, entry.name))
                        .is_ok()
                });
                if is_anchor || is_focus || is_mark || is_selected {
                    if let Ok(pos) = rows.binary_search_by(|&candidate| {
                        engine.compare_sparse_rows(
                            candidate as usize,
                            row,
                            self.settings.sort,
                            self.settings.descending,
                        )
                    }) {
                        if is_anchor {
                            first(&mut anchor, pos);
                        }
                        if is_focus {
                            first(&mut focus, pos);
                        }
                        if is_mark {
                            first(&mut mark, pos);
                        }
                        if is_selected {
                            selection.push(pos);
                        }
                    }
                }
            });
        selection.sort_unstable();
        ViewPosition {
            top: anchor.unwrap_or(self.top).min(rows.len().saturating_sub(1)),
            row_height: self.row_height,
            selected: focus,
            selection_mark: mark,
            selection,
        }
    }
    fn locate_by_scan(&self, engine: &SearchEngine, rows: &RowOrder) -> ViewPosition {
        let index = engine.index();
        let locate = |target: &Option<RowTarget>| {
            target.as_ref().and_then(|target| {
                let parent = index.folders.find_path(&target.parent)?;
                rows.iter().position(|&row| {
                    let entry = index.entry(row as usize);
                    entry.parent == parent && entry.name == target.name
                })
            })
        };
        ViewPosition {
            top: locate(&self.anchor)
                .unwrap_or(self.top)
                .min(rows.len().saturating_sub(1)),
            row_height: self.row_height,
            selected: locate(&self.selected),
            selection_mark: locate(&self.selection_mark),
            selection: if self.selection.is_empty() {
                Vec::new()
            } else {
                let parent_cache: HashMap<u32, &str> = self
                    .selection_parents
                    .iter()
                    .filter_map(|parent| {
                        index
                            .folders
                            .find_path(parent)
                            .map(|id| (id, parent.as_str()))
                    })
                    .collect();
                rows.iter()
                    .enumerate()
                    .filter_map(|(position, &row)| {
                        let entry = index.entry(row as usize);
                        let parent = parent_cache.get(&entry.parent)?;
                        self.selection
                            .binary_search(&selection_identity(parent, entry.name))
                            .is_ok()
                            .then_some(position)
                    })
                    .collect()
            },
        }
    }
}
enum CacheRequest {
    Save(Arc<Index>),
    Retire(Option<Arc<SearchEngine>>, RowOrder),
    Flush(Sender<()>),
    Stop,
}

/// Coalesce saves only within the same side of a flush barrier. The elevated
/// indexer must never be followed by an older ordinary snapshot still queued
/// in this writer. Stop also finishes its preceding save before exiting.
fn run_cache_requests(receiver: Receiver<CacheRequest>, mut save: impl FnMut(&Index)) {
    'writer: while let Ok(request) = receiver.recv() {
        match request {
            CacheRequest::Save(mut index) => loop {
                match receiver.try_recv() {
                    Ok(CacheRequest::Save(newest)) => index = newest,
                    Ok(CacheRequest::Flush(reply)) => {
                        save(&index);
                        let _ = reply.send(());
                        continue 'writer;
                    }
                    Ok(CacheRequest::Stop) => {
                        save(&index);
                        break 'writer;
                    }
                    Ok(CacheRequest::Retire(engine, rows)) => {
                        drop(engine);
                        drop(rows);
                    }
                    Err(_) => {
                        save(&index);
                        continue 'writer;
                    }
                }
            },
            CacheRequest::Flush(reply) => {
                let _ = reply.send(());
            }
            CacheRequest::Stop => break,
            CacheRequest::Retire(engine, rows) => {
                drop(engine);
                drop(rows);
            }
        }
    }
}

fn flush_cache_before_fast(
    writer: &Sender<CacheRequest>,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let (reply, received) = mpsc::channel();
    writer
        .send(CacheRequest::Flush(reply))
        .map_err(|_| "인덱스 저장 작업이 종료되었습니다.".to_owned())?;
    let started = Instant::now();
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("인덱싱을 취소했습니다.".into());
        }
        match received.recv_timeout(Duration::from_millis(100)) {
            Ok(()) => return Ok(()),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err("인덱스 저장 작업이 종료되었습니다.".into());
            }
            Err(mpsc::RecvTimeoutError::Timeout)
                if started.elapsed() >= Duration::from_secs(30) =>
            {
                return Err(
                    "이전 인덱스 저장이 완료되지 않았습니다. 잠시 후 다시 실행하세요.".into(),
                );
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

#[derive(Clone)]
struct EventSender {
    tx: SyncSender<AppEvent>,
    hwnd: isize,
    wake_pending: Arc<AtomicBool>,
    stopped: Arc<AtomicBool>,
}
impl EventSender {
    fn send(&self, event: AppEvent) {
        let mut event = event;
        loop {
            if self.stopped.load(Ordering::Acquire) {
                return;
            }
            match self.tx.try_send(event) {
                Ok(()) => {
                    self.wake();
                    return;
                }
                Err(mpsc::TrySendError::Full(pending)) => {
                    event = pending;
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(mpsc::TrySendError::Disconnected(_)) => return,
            }
        }
    }
    fn wake(&self) {
        if !self.wake_pending.swap(true, Ordering::AcqRel) {
            unsafe {
                PostMessageW(self.hwnd as HWND, WORK, 0, 0);
            }
        }
    }
}

const MAX_WATCH_PATHS: usize = 4096;
const MAX_WATCH_BYTES: usize = 2 * 1024 * 1024;
const MAX_DIRTY_FOLDERS: usize = 256;
const FULL_RECOVERY_INTERVAL: Duration = Duration::from_secs(30);
fn watch_key(path: &Path) -> PathBuf {
    PathBuf::from(path.to_string_lossy().replace('/', "\\").to_lowercase())
}

fn background_priority() {
    unsafe {
        if SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) == 0 {
            SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
        }
    }
}

/// Keep recovery sorting out of the foreground search pool, including its
/// parallel tasks. Windows background mode lowers CPU, I/O and memory priority.
fn background_work<T: Send>(work: impl FnOnce() -> T + Send) -> T {
    static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
    POOL.get_or_init(|| {
        let available = std::thread::available_parallelism().map_or(1, usize::from);
        rayon::ThreadPoolBuilder::new()
            .num_threads(available.saturating_sub(1).clamp(1, 2))
            .thread_name(|n| format!("recovery-{n}"))
            .start_handler(|_| background_priority())
            .build()
            .expect("background pool")
    })
    .install(work)
}

#[derive(Default)]
struct WatchBatch {
    paths: HashMap<PathBuf, bool>,
    // Fold only comparison keys. I/O must retain the original UTF-16 path:
    // Unicode lowercasing can change the actual filename (e.g. capital I-dot).
    originals: HashMap<PathBuf, PathBuf>,
    bytes: usize,
    overflow: bool,
    notified: bool,
    problem: Option<String>,
    started: Option<Instant>,
    retry_after: Option<Instant>,
    compacted: bool,
    reconnect: bool,
    full_scan_after: Option<Instant>,
    roots: Vec<PathBuf>,
}
impl WatchBatch {
    fn parent_scope(&self, path: &Path) -> PathBuf {
        let parent = path.parent().unwrap_or(path);
        let key = watch_key(path);
        if let Some(root) = self
            .roots
            .iter()
            .find(|root| key.starts_with(watch_key(root)))
        {
            if !watch_key(parent).starts_with(watch_key(root)) {
                return root.clone();
            }
        }
        parent.to_owned()
    }
    fn insert_scope(&mut self, path: PathBuf) {
        let key = watch_key(&path);
        if key.ancestors().any(|p| self.paths.get(p) == Some(&true)) {
            return;
        }
        self.paths.retain(|p, _| !p.starts_with(&key));
        self.originals.retain(|p, _| !p.starts_with(&key));
        self.paths.insert(key.clone(), true);
        self.originals.insert(key, path);
    }
    fn compact_paths(&mut self) {
        self.compacted = true;
        let paths = std::mem::take(&mut self.paths);
        let mut originals = std::mem::take(&mut self.originals);
        // A directory-create notification is often delivered as Create(Any).
        // Descendant notifications prove it is a directory: keep that scope
        // rather than accidentally widening a new build folder to the root.
        let mut directories = std::collections::HashSet::new();
        for path in paths.keys() {
            for ancestor in path.ancestors().skip(1) {
                if paths.contains_key(ancestor) {
                    directories.insert(ancestor.to_owned());
                }
            }
        }
        // Every scope is known up front. Deduplicate first, then check each
        // ancestor against the hash table instead of scanning all siblings for
        // every notification while the UI is waiting for the inbox lock.
        let mut scopes = HashMap::new();
        for (key, _) in paths {
            let path = originals.remove(&key).unwrap_or_else(|| key.clone());
            let scope = if directories.contains(&key) {
                path
            } else {
                self.parent_scope(&path)
            };
            scopes.entry(watch_key(&scope)).or_insert(scope);
        }
        for (key, path) in &scopes {
            if key.ancestors().skip(1).any(|a| scopes.contains_key(a)) {
                continue;
            }
            self.paths.insert(key.clone(), true);
            self.originals.insert(key.clone(), path.clone());
        }
        self.bound_scopes();
    }
    fn bound_scopes(&mut self) {
        use std::collections::{BTreeMap, BinaryHeap};
        let cost = |key: &Path, path: &Path| {
            key.as_os_str().as_encoded_bytes().len() * 2 + path.as_os_str().as_encoded_bytes().len()
        };
        self.bytes = self
            .originals
            .iter()
            .map(|(key, original)| cost(key, original))
            .sum();
        if self.paths.len() <= MAX_DIRTY_FOLDERS && self.bytes <= MAX_WATCH_BYTES {
            return;
        }
        // Widen one deepest scope at a time. In component order, a folder and
        // all of its descendants form a contiguous range. Stale heap entries
        // are skipped once a sibling's parent has already covered them.
        let mut current: BTreeMap<_, _> = self.originals.drain().collect();
        let mut deepest: BinaryHeap<_> = current
            .keys()
            .map(|p| (p.components().count(), p.clone()))
            .collect();
        self.paths.clear();
        while current.len() > MAX_DIRTY_FOLDERS || self.bytes > MAX_WATCH_BYTES {
            let Some((_, key)) = deepest.pop() else {
                self.overflow = true;
                self.bytes = 0;
                return;
            };
            let Some(original) = current.get(&key) else {
                continue;
            };
            let parent = self.parent_scope(original);
            let prefix = watch_key(&parent);
            if prefix == key || !key.starts_with(&prefix) {
                continue;
            }
            let children: Vec<_> = current
                .range(prefix.clone()..)
                .take_while(|(k, _)| k.starts_with(&prefix))
                .map(|(k, _)| k.clone())
                .collect();
            for child in children {
                if let Some(original) = current.remove(&child) {
                    self.bytes -= cost(&child, &original);
                }
            }
            self.bytes += cost(&prefix, &parent);
            deepest.push((prefix.components().count(), prefix.clone()));
            current.insert(prefix, parent);
        }
        self.paths = current.keys().map(|k| (k.clone(), true)).collect();
        self.originals = current.into_iter().collect();
    }
    fn add(&mut self, event: Event) -> bool {
        if self.overflow {
            return false;
        }
        if matches!(event.kind, EventKind::Access(_)) {
            return false;
        }
        self.started.get_or_insert_with(Instant::now);
        if event.need_rescan()
            || matches!(event.kind, EventKind::Any | EventKind::Other)
            || event.paths.is_empty()
        {
            self.overflow = true;
            self.reconnect = true;
            self.paths.clear();
            self.originals.clear();
            self.bytes = 0;
        } else {
            let recursive = matches!(
                event.kind,
                EventKind::Create(_)
                    | EventKind::Remove(_)
                    | EventKind::Modify(notify::event::ModifyKind::Name(_))
            );
            for path in event.paths {
                let key = watch_key(&path);
                if self.compacted {
                    // A timestamp change on an already covered directory must
                    // not promote that directory's scope to its parent.
                    if key.ancestors().any(|p| self.paths.get(p) == Some(&true)) {
                        continue;
                    }
                    self.insert_scope(self.parent_scope(&path));
                    self.bound_scopes();
                    continue;
                }
                if let Some(old) = self.paths.get_mut(&key) {
                    *old |= recursive;
                    continue;
                }
                let bytes = path.as_os_str().as_encoded_bytes().len()
                    + key.as_os_str().as_encoded_bytes().len() * 2;
                if self.paths.len() >= MAX_WATCH_PATHS
                    || self.bytes.saturating_add(bytes) > MAX_WATCH_BYTES
                {
                    self.compact_paths();
                    if !key.ancestors().any(|p| self.paths.get(p) == Some(&true)) {
                        self.insert_scope(self.parent_scope(&path));
                    }
                    self.bound_scopes();
                    continue;
                }
                self.bytes += bytes;
                self.paths.insert(key.clone(), recursive);
                self.originals.insert(key, path);
            }
        }
        if self.notified {
            false
        } else {
            self.notified = true;
            true
        }
    }
}
#[derive(Clone, Default)]
struct WatchInbox(Arc<Mutex<WatchBatch>>);
impl WatchInbox {
    fn fail(&self, error: String, hwnd: isize) {
        let mut state = self.0.lock().unwrap_or_else(|p| p.into_inner());
        state.paths.clear();
        state.originals.clear();
        state.bytes = 0;
        state.overflow = true;
        state.reconnect = true;
        state.started.get_or_insert_with(Instant::now);
        state.problem = Some(error.chars().take(512).collect());
        let wake = !state.notified;
        state.notified = true;
        drop(state);
        if wake {
            unsafe {
                PostMessageW(hwnd as HWND, WATCH_WORK, 0, 0);
            }
        }
    }
    fn enqueue(&self, event: Event, hwnd: isize) {
        let wake = self.0.lock().unwrap_or_else(|p| p.into_inner()).add(event);
        if wake {
            unsafe {
                PostMessageW(hwnd as HWND, WATCH_WORK, 0, 0);
            }
        }
    }
    fn is_empty(&self) -> bool {
        let state = self.0.lock().unwrap_or_else(|p| p.into_inner());
        state.paths.is_empty() && !state.overflow
    }
    fn reset(&self) {
        let mut state = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let roots = std::mem::take(&mut state.roots);
        *state = WatchBatch {
            roots,
            ..WatchBatch::default()
        };
    }
    fn delay_ms(&self, foreground: bool) -> u32 {
        let state = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(deadline) = state.retry_after {
            return deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .clamp(1, u32::MAX as u128) as u32;
        }
        if state.overflow {
            return state.full_scan_after.map_or(1, |deadline| {
                deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis()
                    .clamp(1, u32::MAX as u128) as u32
            });
        }
        let target = if state.compacted {
            if foreground { 2000 } else { 5000 }
        } else if foreground {
            80u32
        } else {
            15_000u32
        };
        let elapsed = state.started.map_or(0, |started| {
            started.elapsed().as_millis().min(u32::MAX as u128) as u32
        });
        target.saturating_sub(elapsed).max(1)
    }
    fn take_work(&self) -> (Result<Vec<Event>, String>, bool, bool, bool) {
        // Consume an overflow too: new notifications must accumulate while
        // the recovery scan is running, and wake the next update afterwards.
        let mut guard = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let mut state = std::mem::take(&mut *guard);
        guard.full_scan_after = state.full_scan_after;
        guard.roots = state.roots.clone();
        drop(guard);
        let full = state.overflow
            || state
                .roots
                .iter()
                .any(|root| state.paths.get(&watch_key(root)) == Some(&true));
        if state.overflow {
            return (
                Err(state
                    .problem
                    .clone()
                    .unwrap_or_else(|| "파일 변경 알림이 누락되었습니다.".into())),
                true,
                state.reconnect,
                true,
            );
        }
        (
            Ok(state
                .paths
                .into_iter()
                .map(|(path, recursive)| {
                    let path = state.originals.remove(&path).unwrap_or(path);
                    let kind = if recursive {
                        notify::event::ModifyKind::Name(notify::event::RenameMode::Any)
                    } else {
                        notify::event::ModifyKind::Data(notify::event::DataChange::Any)
                    };
                    Event::new(EventKind::Modify(kind)).add_path(path)
                })
                .collect()),
            state.compacted,
            state.reconnect,
            full,
        )
    }
    #[cfg(test)]
    fn take(&self) -> Result<Vec<Event>, String> {
        self.take_work().0
    }
    fn retry_rescan(&self) {
        let mut state = self.0.lock().unwrap_or_else(|p| p.into_inner());
        state.paths.clear();
        state.originals.clear();
        state.bytes = 0;
        state.overflow = true;
        state.notified = true;
        state.retry_after = Some(Instant::now() + Duration::from_secs(30));
    }
    fn recovery_finished(&self) {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .full_scan_after = Some(Instant::now() + FULL_RECOVERY_INTERVAL);
    }
    fn requires_full_scan(&self, roots: &[PathBuf]) -> bool {
        let state = self.0.lock().unwrap_or_else(|p| p.into_inner());
        state.overflow
            || roots.iter().any(|root| {
                state.paths.get(&PathBuf::from(
                    root.to_string_lossy().replace('/', "\\").to_lowercase(),
                )) == Some(&true)
            })
    }
    fn full_scan_delay_ms(&self) -> u32 {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .full_scan_after
            .map_or(1, |deadline| {
                deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis()
                    .clamp(1, u32::MAX as u128) as u32
            })
    }
}

/// The watcher is created, reattached and destroyed on its owning worker.
/// Dropping this handle never joins notify's I/O thread on the UI thread.
struct WatcherHandle {
    stop: Sender<()>,
    ready: Arc<AtomicBool>,
}

// A service checkpoint can publish a new manifest or cumulative delta. Its
// directory is watched non-recursively; the existing poll still reconciles
// missed events and keeps hidden windows at their normal cadence.
struct ResidentWatch {
    dirty: Arc<AtomicBool>,
    stopped: Arc<AtomicBool>,
    wake_worker: SyncSender<()>,
}
impl ResidentWatch {
    fn start(events: EventSender) -> Option<Self> {
        let dirty = Arc::new(AtomicBool::new(false));
        let stopped = Arc::new(AtomicBool::new(false));
        let (wake_worker, wait) = mpsc::sync_channel(1);
        let changed = dirty.clone();
        let cancel = stopped.clone();
        let retry = wake_worker.clone();
        std::thread::Builder::new()
            .name("service-publications".into())
            .spawn(move || {
                let watch_stopped = cancel.clone();
                let notify_ui = move || {
                    if !events.stopped.load(Ordering::Acquire)
                        && !watch_stopped.load(Ordering::Acquire)
                        && !changed.swap(true, Ordering::AcqRel)
                    {
                        events.wake();
                    }
                };
                while !cancel.load(Ordering::Acquire) {
                    let watcher = crate::resident::current_directory().ok().and_then(|dir| {
                        let notify_ui = notify_ui.clone();
                        let retry = retry.clone();
                        let mut watcher =
                            notify::recommended_watcher(move |event: notify::Result<Event>| {
                                match event {
                                    Ok(event)
                                        if matches!(
                                            event.kind,
                                            EventKind::Create(_)
                                                | EventKind::Modify(_)
                                                | EventKind::Remove(_)
                                        ) && event.paths.iter().any(|p| {
                                            p.file_name().and_then(|n| n.to_str()).is_some_and(
                                                |name| {
                                                    name.eq_ignore_ascii_case("current.json")
                                                        || name.eq_ignore_ascii_case("changes.json")
                                                },
                                            )
                                        }) =>
                                    {
                                        notify_ui()
                                    }
                                    Err(_) => {
                                        let _ = retry.try_send(());
                                    }
                                    _ => {}
                                }
                            })
                            .ok()?;
                        watcher.watch(&dir, RecursiveMode::NonRecursive).ok()?;
                        Some(watcher)
                    });
                    // Reopen after errors or directory replacement. Reconcile
                    // once after each attachment, including the registration gap.
                    let delay = if watcher.is_some() {
                        notify_ui();
                        Duration::from_secs(300)
                    } else {
                        Duration::from_secs(10)
                    };
                    let _ = wait.recv_timeout(delay);
                    drop(watcher);
                }
            })
            .ok()?;
        Some(Self {
            dirty,
            stopped,
            wake_worker,
        })
    }
}
impl Drop for ResidentWatch {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        let _ = self.wake_worker.try_send(());
    }
}
impl Drop for WatcherHandle {
    fn drop(&mut self) {
        let _ = self.stop.send(());
    }
}
fn wait_for_watcher(ready: Option<&AtomicBool>, cancel: &AtomicBool) -> Result<(), String> {
    let started = Instant::now();
    while ready.is_some_and(|ready| !ready.load(Ordering::Acquire)) {
        if cancel.load(Ordering::Relaxed) {
            return Err("인덱싱을 취소했습니다.".into());
        }
        if started.elapsed() >= Duration::from_secs(30) {
            return Err("변경 감시 연결 시간이 초과되었습니다.".into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

/// The UI keeps the previous immutable snapshot available for searching.
/// Expensive copies, disk reads and recovery all happen on the update worker.
fn refresh_snapshot(
    engine: Arc<SearchEngine>,
    events: Result<Vec<Event>, String>,
    cancel: &AtomicBool,
    progress: impl Fn(indexer::ScanProgress),
) -> Result<(Arc<SearchEngine>, bool), String> {
    if let Ok(events) = events {
        if !indexer::has_relevant_changes(engine.index(), &events)
            || !indexer::metadata_changes_needed(engine.index(), &events)
        {
            return Ok((engine, false));
        }
        if cancel.load(Ordering::Relaxed) {
            return Err("인덱싱을 취소했습니다.".into());
        }
        if let Ok(index) =
            indexer::apply_changes_cancellable(engine.index(), &events, cancel, &progress)
        {
            return Ok((Arc::new(SearchEngine::new(Arc::new(index))), true));
        }
        if cancel.load(Ordering::Relaxed) {
            return Err("인덱싱을 취소했습니다.".into());
        }
        // A missing parent (e.g. a directory moved during delivery) needs only
        // its nearest indexed ancestor, not every configured drive.
        let mut scopes = WatchBatch::default();
        for path in events.iter().flat_map(|event| &event.paths) {
            if let Some(parent) = path.ancestors().skip(1).find(|parent| {
                engine
                    .index()
                    .folders
                    .find_path(&parent.to_string_lossy())
                    .is_some()
            }) {
                scopes.insert_scope(parent.to_owned());
            } else {
                return Err("변경 경로의 검색 범위를 확인할 수 없습니다.".into());
            }
        }
        let recovery: Vec<_> = scopes
            .originals
            .into_values()
            .map(|path| {
                Event::new(EventKind::Modify(notify::event::ModifyKind::Name(
                    notify::event::RenameMode::Any,
                )))
                .add_path(path)
            })
            .collect();
        let index =
            indexer::apply_changes_cancellable(engine.index(), &recovery, cancel, progress)?;
        return Ok((Arc::new(SearchEngine::new(Arc::new(index))), true));
    }
    // Overflow, lost parents and uncertain events are repaired automatically.
    // Keep the original snapshot if recovery fails; never load an older cache.
    let index = indexer::rescan(engine.index(), cancel, progress)?;
    Ok((Arc::new(SearchEngine::new(Arc::new(index))), true))
}

struct App {
    panel: panels::Panel,
    preview_worker: Option<preview::Worker>,
    calendar_day: Option<chrono::NaiveDate>,
    dpi: u32,
    hwnd: HWND,
    query: HWND,
    query_frame: HWND,
    clear_query: HWND,
    highlighter: crate::highlight::Highlighter,
    highlight_path: bool,
    list: HWND,
    status: HWND,
    regex: HWND,
    path: HWND,
    case: HWND,
    kind: HWND,
    settings_window: HWND,
    hotkey_edit: HWND,
    roots_edit: HWND,
    excluded_edit: HWND,
    font_edit: HWND,
    auto_fast: HWND,
    auto_release: HWND,
    release_busy: bool,
    release_text: String,
    available_release: Option<updater::Release>,
    staged_release: Option<updater::StagedUpdate>,
    settings_error: HWND,
    hotkey_paused: bool,
    font: HFONT,
    text_height: i32,
    advances: text_metrics::Advances,
    background: HBRUSH,
    input_background: HBRUSH,
    settings: Settings,
    shell: Option<Shell>,
    events: EventSender,
    event_rx: Receiver<AppEvent>,
    search_tx: Sender<Option<SearchRequest>>,
    latest_search: Arc<AtomicU64>,
    prepare_tx: Sender<PrepareRequest>,
    icon_tx: SyncSender<String>,
    cache_tx: Sender<CacheRequest>,
    cache_thread: Option<std::thread::JoinHandle<()>>,
    engine: Option<Arc<SearchEngine>>,
    staged_engine: Option<Arc<SearchEngine>>,
    staged_cache_dirty: bool,
    staged_message: String,
    startup_sync_pending: bool,
    prepared_update: Option<Box<PreparedUpdate>>,
    full_recovery: bool,
    recovery_label: &'static str,
    resident_active: bool,
    resident_watch: Option<ResidentWatch>,
    live_files: Option<crate::live_files::LiveWatch>,
    live_revision: u64,
    resident_base: Option<Arc<Index>>,
    downloads: Option<crate::downloads::DownloadFolder>,
    displayed_downloads: Option<Arc<crate::downloads::Listing>>,
    service_read_deferred: bool,
    staged_downloads: bool,
    deferred_empty: Option<(u64, f64, Option<ViewPosition>)>,
    resident_checkpoint: u128,
    resident_loading: bool,
    resident_installing: bool,
    resident_request_at: Instant,
    resident_request_barrier: u128,
    resident_delta_stamp: Option<std::time::SystemTime>,
    rows: RowOrder,
    accessibility: Option<crate::accessibility::Accessibility>,
    accessibility_epoch: u64,
    rows_revision: u64,
    rows_sequence: Option<u64>,
    list_frozen: bool,
    saved_view: Option<SavedView>,
    display_total: usize,
    status_text: RefCell<String>,
    context_menu_active: bool,
    drag_active: bool,
    file_operation_in_progress: bool,
    file_refresh_pending: bool,
    exit_after_file_operation: bool,
    discard_cache_on_exit: bool,
    refresh_after_operation: Option<bool>,
    frozen_copies: FrozenCopies,
    display_rows: Viewport,
    paint_surface: Option<row_bitmap::Surface>,
    paint_columns: Option<([i32; 5], i32)>,
    display_key: Option<(String, SearchOptions)>,
    display_revision: u64,
    recent_viewports: VecDeque<SavedViewport>,
    sequence: u64,
    revision: u64,
    generation: u64,
    cancel: Arc<AtomicBool>,
    indexing: bool,
    updating: bool,
    searching: bool,
    elapsed: f64,
    index_message: String,
    notice: String,
    watcher: Option<WatcherHandle>,
    pending: WatchInbox,
    cache_dirty: bool,
    cache_save_scheduled: bool,
    icons: HashMap<String, i32>,
    pending_icons: HashSet<String>,
    icon_list: isize,
    pending_body_paint: bool,
    last_layout: (i32, i32),
    initializing: bool,
    opening_cache: Option<Receiver<Option<CachedSnapshot>>>,
    rename_target: Option<String>,
}

unsafe fn dialog_key_message(window: HWND, msg: &MSG) -> bool {
    (WM_KEYFIRST..=WM_KEYLAST).contains(&msg.message)
        && !window.is_null()
        && unsafe { IsWindowVisible(window) != 0 && IsWindowEnabled(window) != 0 }
        && (msg.hwnd == window || unsafe { IsChild(window, msg.hwnd) != 0 })
}

pub fn run(settings: Settings) -> Result<(), String> {
    run_after_update(settings, None)
}

pub fn run_after_update(settings: Settings, upgraded: Option<String>) -> Result<(), String> {
    // The initial snapshot is read-only and predates this process. Open it
    // alongside Win32/COM initialization, then publish after the watcher is ready.
    let (cache_ready, opening_cache) = mpsc::channel();
    let (window_ready, window) = mpsc::channel();
    let (search_tx, requests) = mpsc::channel();
    let latest_search = Arc::new(AtomicU64::new(0));
    let worker_latest = latest_search.clone();
    let opening_settings = settings.clone();
    std::thread::Builder::new()
        .name("search".into())
        .spawn(move || {
            search_worker(
                opening_settings,
                cache_ready,
                window,
                requests,
                worker_latest,
            )
        })
        .map_err(|e| e.to_string())?;
    unsafe {
        struct ComGuard(bool);
        impl Drop for ComGuard {
            fn drop(&mut self) {
                if self.0 {
                    unsafe {
                        CoUninitialize();
                    }
                }
            }
        }
        let _com = ComGuard(CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) >= 0);
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let common = INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_LISTVIEW_CLASSES | ICC_STANDARD_CLASSES,
        };
        InitCommonControlsEx(&common);
        let instance = GetModuleHandleW(null());
        let background = CreateSolidBrush(BG);
        let classes: [(&str, WNDPROC); 3] = [
            (panels::CLASS_NAME, Some(panels::proc)),
            (CLASS, Some(main_proc)),
            (SETTINGS_CLASS, Some(settings_proc)),
        ];
        for (name, procedure) in classes {
            let class_name = wide(name);
            let class = WNDCLASSW {
                style: CS_DBLCLKS,
                lpfnWndProc: procedure,
                hInstance: instance,
                hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                hIcon: platform::app_icon(false),
                hbrBackground: background,
                lpszClassName: class_name.as_ptr(),
                ..zeroed()
            };
            RegisterClassW(&class);
        }
        let (tx, rx) = mpsc::sync_channel(4);
        let (prepare_tx, _) = mpsc::channel();
        let (icon_tx, _) = mpsc::sync_channel(64);
        let (cache_tx, _) = mpsc::channel();
        let pos = settings
            .window_pos
            .unwrap_or([CW_USEDEFAULT as f32, CW_USEDEFAULT as f32]);
        let mut app = Box::new(App {
            panel: Default::default(),
            preview_worker: None,
            calendar_day: None,
            dpi: 96,
            hwnd: null_mut(),
            query: null_mut(),
            query_frame: null_mut(),
            clear_query: null_mut(),
            highlighter: crate::highlight::Highlighter::default(),
            highlight_path: false,
            list: null_mut(),
            status: null_mut(),
            regex: null_mut(),
            path: null_mut(),
            case: null_mut(),
            kind: null_mut(),
            settings_window: null_mut(),
            hotkey_edit: null_mut(),
            roots_edit: null_mut(),
            excluded_edit: null_mut(),
            font_edit: null_mut(),
            auto_fast: null_mut(),
            auto_release: null_mut(),
            release_busy: false,
            release_text: format!("현재 v{}", updater::VERSION),
            available_release: None,
            staged_release: None,
            settings_error: null_mut(),
            hotkey_paused: false,
            font: null_mut(),
            text_height: 0,
            advances: text_metrics::Advances::default(),
            background,
            input_background: CreateSolidBrush(INPUT_BG),
            settings,
            shell: None,
            events: EventSender {
                tx,
                hwnd: 0,
                wake_pending: Arc::new(AtomicBool::new(false)),
                stopped: Arc::new(AtomicBool::new(false)),
            },
            event_rx: rx,
            search_tx,
            latest_search,
            prepare_tx,
            icon_tx,
            cache_tx,
            cache_thread: None,
            engine: None,
            staged_engine: None,
            staged_cache_dirty: false,
            staged_message: String::new(),
            startup_sync_pending: false,
            prepared_update: None,
            full_recovery: false,
            recovery_label: "변경분 반영 중",
            resident_active: false,
            resident_watch: None,
            live_files: None,
            live_revision: 0,
            resident_base: None,
            downloads: None,
            displayed_downloads: None,
            service_read_deferred: false,
            staged_downloads: false,
            deferred_empty: None,
            resident_checkpoint: 0,
            resident_loading: false,
            resident_installing: false,
            resident_request_at: Instant::now() - Duration::from_secs(20),
            resident_request_barrier: 0,
            resident_delta_stamp: None,
            rows: RowOrder::default(),
            accessibility: None,
            accessibility_epoch: 0,
            rows_revision: 0,
            rows_sequence: None,
            list_frozen: false,
            saved_view: None,
            display_total: 0,
            status_text: RefCell::new(String::new()),
            context_menu_active: false,
            drag_active: false,
            file_operation_in_progress: false,
            file_refresh_pending: false,
            exit_after_file_operation: false,
            discard_cache_on_exit: false,
            refresh_after_operation: None,
            frozen_copies: FrozenCopies::default(),
            display_rows: [const { None }; 128],
            paint_surface: None,
            paint_columns: None,
            display_key: None,
            display_revision: 0,
            recent_viewports: VecDeque::new(),
            sequence: 0,
            revision: 0,
            generation: 0,
            cancel: Arc::new(AtomicBool::new(false)),
            indexing: false,
            updating: false,
            searching: false,
            elapsed: 0.0,
            index_message: "인덱스 준비 중".into(),
            notice: String::new(),
            watcher: None,
            pending: WatchInbox::default(),
            cache_dirty: false,
            cache_save_scheduled: false,
            icons: HashMap::new(),
            pending_icons: HashSet::new(),
            icon_list: 0,
            pending_body_paint: false,
            last_layout: (0, 0),
            initializing: true,
            opening_cache: Some(opening_cache),
            rename_target: None,
        });
        let hwnd = CreateWindowExW(
            0,
            wide(CLASS).as_ptr(),
            wide("Hyperfinder  —  파일 검색   ·   예시  *파일명*.xlsx").as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            pos[0] as i32,
            pos[1] as i32,
            app.settings.window_size[0] as i32,
            app.settings.window_size[1] as i32,
            null_mut(),
            null_mut(),
            instance,
            app.as_mut() as *mut App as _,
        );
        if hwnd.is_null() {
            return Err(format!("창 생성 실패: {}", GetLastError()));
        }
        SendMessageW(
            hwnd,
            WM_SETICON,
            ICON_SMALL as usize,
            platform::app_icon(true) as isize,
        );
        SendMessageW(
            hwnd,
            WM_SETICON,
            ICON_BIG as usize,
            platform::app_icon(false) as isize,
        );
        app.events.hwnd = hwnd as isize;
        let _ = window_ready.send(app.events.clone());
        app.initialize();
        if upgraded.is_some() && crate::resident::needs_upgrade() {
            app.upgrade_resident(upgraded);
        }
        ShowWindow(
            hwnd,
            if app.settings.maximized {
                SW_SHOWMAXIMIZED
            } else {
                SW_SHOW
            },
        );
        SetFocus(app.query);
        let mut msg: MSG = zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            if dialog_key_message(app.panel.hwnd, &msg) {
                if app.panel_keyboard(&msg) || IsDialogMessageW(app.panel.hwnd, &msg) != 0 {
                    continue;
                }
            } else if dialog_key_message(app.settings_window, &msg) {
                if GetFocus() == app.hotkey_edit {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                    continue;
                }
                if msg.message == WM_KEYDOWN && msg.wParam == VK_ESCAPE as usize {
                    DestroyWindow(app.settings_window);
                    continue;
                }
                if IsDialogMessageW(app.settings_window, &msg) != 0 {
                    continue;
                }
            } else if dialog_key_message(app.hwnd, &msg)
                && (app.keyboard(&msg)
                    || (app.rename_target.is_none() && IsDialogMessageW(app.hwnd, &msg) != 0))
            {
                continue;
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        app.events.stopped.store(true, Ordering::Release);
        app.cancel.store(true, Ordering::Relaxed);
        app.watcher = None;
        app.live_files = None;
        app.downloads = None;
        app.resident_watch = None;
        let _ = app.settings.save();
        if app.cache_dirty {
            if let Some(engine) = &app.engine {
                let _ = app
                    .cache_tx
                    .send(CacheRequest::Save(engine.index().clone()));
            }
        }
        let _ = app.cache_tx.send(CacheRequest::Stop);
        if let Some(worker) = app.cache_thread.take() {
            let _ = worker.join();
        }
        // A failed refresh after deleting must not resurrect stale results on
        // the next launch. Remove only our derived cache, after its writer stops.
        let cache_cleanup = if app.discard_cache_on_exit {
            std::fs::remove_file(cache_path()).or_else(|error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    Ok(())
                } else {
                    Err(error)
                }
            })
        } else {
            Ok(())
        };
        app.shell = None;
        DeleteObject(app.font);
        DeleteObject(app.input_background);
        DeleteObject(app.background);
        cache_cleanup.map_err(|error| format!("이전 검색 캐시를 정리할 수 없습니다: {error}"))?;
    }
    Ok(())
}

unsafe extern "system" fn main_proc(hwnd: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if let Some(result) = crate::shell_menu::handle_message(message, w, l) {
        return result;
    }
    if message == WM_NCCREATE {
        let create = &*(l as *const CREATESTRUCTW);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        (*(create.lpCreateParams as *mut App)).hwnd = hwnd;
    }
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut App;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, message, w, l);
    }
    let app = &mut *ptr;
    match message {
        WM_CREATE => {
            app.dpi = GetDpiForWindow(hwnd).max(96);
            let tray = Shell::begin_native(hwnd as isize, SHELL_EVENT, &app.settings.hotkey);
            app.create_controls();
            match tray() {
                Ok(shell) => {
                    if let Some(error) = &shell.hotkey_error {
                        app.notice = error.clone();
                    }
                    app.shell = Some(shell);
                }
                Err(error) => app.notice = error,
            }
            0
        }
        WM_SIZE => {
            if w == SIZE_MINIMIZED as usize {
                return 0;
            }
            let mut client = RECT::default();
            GetClientRect(hwnd, &mut client);
            if app.last_layout != (client.right, client.bottom) {
                app.layout();
            }
            if !app.initializing {
                app.defer_save();
            }
            0
        }
        WM_MOVE | WM_EXITSIZEMOVE => {
            if !app.initializing {
                app.defer_save();
            }
            DefWindowProcW(hwnd, message, w, l)
        }
        WM_DPICHANGED => {
            app.dpi = (w as u32 & 0xffff).max(96);
            let r = &*(l as *const RECT);
            SetWindowPos(
                hwnd,
                null_mut(),
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            app.install_font();
            app.layout();
            0
        }
        WM_GETMINMAXINFO => {
            let m = &mut *(l as *mut MINMAXINFO);
            let scale = app.dpi as f32 / 96.0;
            m.ptMinTrackSize = POINT {
                x: app.minimum_window_width(),
                y: (320.0 * scale) as i32,
            };
            0
        }
        WM_COMMAND => {
            app.command((w & 0xffff) as usize, ((w >> 16) & 0xffff) as u32);
            0
        }
        WM_NOTIFY => app.notify(l),
        WM_TIMECHANGE | WM_SETTINGCHANGE | WM_FONTCHANGE | WM_DISPLAYCHANGE => {
            app.display_rows.fill(None);
            app.recent_viewports.clear();
            app.display_key = None;
            if (message == WM_TIMECHANGE || message == WM_SETTINGCHANGE)
                && app.calendar_day.is_some()
            {
                app.submit_search();
            }
            DefWindowProcW(hwnd, message, w, l)
        }
        WM_CLOSE => {
            app.hide();
            0
        }
        WM_DESTROY => {
            app.abort_list_refresh();
            let _ = app.settings.save();
            PostQuitMessage(0);
            0
        }
        WM_ERASEBKGND => {
            let mut r: RECT = zeroed();
            GetClientRect(hwnd, &mut r);
            FillRect(w as HDC, &r, app.background);
            1
        }
        WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => {
            SetTextColor(w as HDC, FG);
            SetBkColor(w as HDC, INPUT_BG);
            app.input_background as LRESULT
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            SetTextColor(w as HDC, FG);
            let input = l as HWND == app.query_frame;
            SetBkColor(w as HDC, if input { INPUT_BG } else { BG });
            if input {
                app.input_background as LRESULT
            } else {
                app.background as LRESULT
            }
        }
        WM_DRAWITEM => {
            let draw = &*(l as *const DRAWITEMSTRUCT);
            match draw.CtlID as usize {
                RESULTS => app.draw_result(draw),
                QUERY_FRAME => app.draw_query_frame(draw),
                CLEAR_QUERY => app.draw_clear_query(draw),
                STATUS => app.draw_status(draw),
                _ => app.draw_button(l),
            }
            1
        }
        WM_MEASUREITEM if w == RESULTS => {
            let measure = &mut *(l as *mut MEASUREITEMSTRUCT);
            measure.itemHeight = app.text_height as u32 + 13 * app.dpi / 96;
            1
        }
        WM_MEASUREITEM if w == KIND => {
            let measure = &mut *(l as *mut MEASUREITEMSTRUCT);
            measure.itemHeight =
                (app.settings.font_size * app.dpi as f32 / 72.0).ceil() as u32 + 16 * app.dpi / 96;
            1
        }
        WM_TIMER => {
            KillTimer(hwnd, w);
            match w {
                IDLE_TIMER if IsWindowVisible(hwnd) == 0 => {
                    if app.searching || app.list_frozen || app.drag_active {
                        SetTimer(hwnd, IDLE_TIMER, 5000, None);
                    } else {
                        app.display_rows.fill(None);
                        app.recent_viewports.clear();
                        app.paint_surface = None;
                        app.preview_worker = None;
                        app.display_key = None;
                        let _ = app.search_tx.send(None);
                    }
                }
                CALENDAR_TIMER if app.calendar_day.is_some() => {
                    if app.calendar_day != Some(Local::now().date_naive()) {
                        app.display_key = None;
                        app.recent_viewports.clear();
                        app.submit_search();
                    } else {
                        SetTimer(hwnd, CALENDAR_TIMER, 30000, None);
                    }
                }
                SAVE_TIMER => {
                    app.remember_geometry();
                    let _ = app.settings.save();
                }
                CHANGE_TIMER => {
                    app.apply_pending();
                    app.finish_file_refresh();
                }
                CACHE_TIMER => {
                    app.cache_save_scheduled = false;
                    app.save_cache();
                }
                ACCESSIBILITY_TIMER => {
                    if let Some(accessibility) = &app.accessibility {
                        accessibility.notify_changed();
                    }
                }
                RELEASE_TIMER if app.settings.check_updates_on_startup => app.check_release(false),
                DOWNLOAD_RETRY_TIMER => {
                    if let Some((seq, elapsed, restore)) = app.deferred_empty.take()
                        && seq == app.sequence
                        && app.searching
                    {
                        app.present_results(seq, Ok((RowOrder::default(), elapsed)), restore);
                    }
                }
                RESIDENT_TIMER => {
                    app.poll_resident();
                    app.schedule_resident_poll();
                }
                STARTUP_SYNC_TIMER if app.settings.fast_index => {
                    if app.indexing
                        || app.updating
                        || app.file_operation_in_progress
                        || app.context_menu_active
                        || app.drag_active
                        || app.rename_target.is_some()
                    {
                        SetTimer(hwnd, STARTUP_SYNC_TIMER, 500, None);
                    } else {
                        app.start_scan_mode(false, false, true);
                    }
                }
                _ => {}
            }
            0
        }
        WORK => {
            app.handle_events();
            0
        }
        ACCESSIBILITY_CHANGED => {
            SetTimer(hwnd, ACCESSIBILITY_TIMER, 50, None);
            0
        }
        SHELL_EVENT => {
            app.handle_shell();
            0
        }
        HEADER_CHANGED => {
            app.remember_columns();
            app.defer_save();
            0
        }
        WATCH_WORK => {
            app.schedule_changes();
            app.update_status();
            0
        }
        LOCAL_FILES_CHANGED => {
            // A timer firing during a snapshot read or sort cannot poll.
            // Keep the notification until the current result is published.
            if let Some(watch) = &app.resident_watch {
                watch.dirty.store(true, Ordering::Release);
            }
            if IsWindowVisible(hwnd) != 0 && IsIconic(hwnd) == 0 {
                SetTimer(hwnd, RESIDENT_TIMER, 1, None);
            }
            0
        }
        WM_ACTIVATE => {
            app.schedule_changes();
            if w as u16 != WA_INACTIVE as u16 && app.resident_active {
                SetTimer(hwnd, RESIDENT_TIMER, 1, None);
            }
            DefWindowProcW(hwnd, message, w, l)
        }
        message if message == WM_APP + 3 => {
            app.show();
            0
        }
        message if message == WM_APP + 4 => {
            app.request_exit();
            0
        }
        #[cfg(test)]
        message if message == WM_APP + 60 => {
            let engine = *Box::from_raw(l as *mut Arc<SearchEngine>);
            app.accept_ready(engine, false);
            0
        }
        #[cfg(test)]
        message if message == WM_APP + 64 => {
            let indexing = app.indexing;
            app.indexing = w != 0;
            *(l as *mut Result<Vec<crate::file_clipboard::DragFile>, String>) =
                app.prepare_drag_files();
            app.indexing = indexing;
            0
        }
        #[cfg(test)]
        message if message == WM_APP + 65 => {
            if w == 2 {
                return app.prepared_update.is_some() as isize;
            }
            app.drag_active = w != 0;
            app.file_operation_in_progress = w != 0;
            if w == 0 {
                app.publish_update();
            }
            0
        }
        _ => DefWindowProcW(hwnd, message, w, l),
    }
}

impl App {
    unsafe fn control(&self, class: &str, text: &str, style: u32, id: usize, parent: HWND) -> HWND {
        self.control_at(
            class,
            text,
            style,
            id,
            parent,
            window_layout::Placement::default(),
        )
    }
    unsafe fn control_at(
        &self,
        class: &str,
        text: &str,
        style: u32,
        id: usize,
        parent: HWND,
        p: window_layout::Placement,
    ) -> HWND {
        let hwnd = CreateWindowExW(
            0,
            wide(class).as_ptr(),
            wide(text).as_ptr(),
            WS_CHILD | style | if p.hidden { 0 } else { WS_VISIBLE },
            p.x,
            p.y,
            p.width,
            p.height,
            parent,
            id as _,
            GetModuleHandleW(null()),
            null(),
        );
        if !self.font.is_null() {
            // The parent is still hidden. Paint once when it is shown.
            SendMessageW(hwnd, WM_SETFONT, self.font as usize, 0);
        }
        hwnd
    }
    unsafe fn create_controls(&mut self) {
        self.install_font();
        let layout = window_layout::Layout::new(self);
        self.query_frame = layout.control(
            self,
            "Static",
            "",
            SS_OWNERDRAW | SS_NOTIFY | WS_CLIPSIBLINGS,
            QUERY_FRAME,
        );
        self.query = layout.control(
            self,
            "Edit",
            &self.settings.query,
            WS_TABSTOP | ES_AUTOHSCROLL as u32,
            QUERY,
        );
        // A focused native cue banner clears the single-line edit's undo
        // record when its last character is removed.
        SendMessageW(
            self.query,
            EM_SETCUEBANNER,
            0,
            wide("파일 또는 폴더 검색").as_ptr() as isize,
        );
        SetWindowSubclass(self.query, Some(query_subclass), QUERY, 0);
        self.clear_query = layout.control(
            self,
            "Button",
            "검색어 지우기",
            WS_TABSTOP | BS_OWNERDRAW as u32,
            CLEAR_QUERY,
        );
        SetWindowPos(
            self.query_frame,
            HWND_BOTTOM,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
        self.regex = layout.control(
            self,
            "Button",
            "정규식",
            WS_TABSTOP | BS_AUTOCHECKBOX as u32,
            REGEX,
        );
        self.path = layout.control(
            self,
            "Button",
            "전체 경로",
            WS_TABSTOP | BS_AUTOCHECKBOX as u32,
            PATH,
        );
        self.case = layout.control(
            self,
            "Button",
            "대소문자",
            WS_TABSTOP | BS_AUTOCHECKBOX as u32,
            CASE,
        );
        for button in [self.regex, self.path, self.case] {
            SetWindowTheme(button, wide("DarkMode_Explorer").as_ptr(), null());
        }
        SendMessageW(
            self.regex,
            BM_SETCHECK,
            (self.settings.mode == SearchMode::Regex) as usize,
            0,
        );
        SendMessageW(self.path, BM_SETCHECK, self.settings.match_path as usize, 0);
        SendMessageW(
            self.case,
            BM_SETCHECK,
            self.settings.case_sensitive as usize,
            0,
        );
        self.kind = layout.control(
            self,
            "ComboBox",
            "",
            WS_TABSTOP
                | CBS_DROPDOWNLIST as u32
                | CBS_OWNERDRAWFIXED as u32
                | CBS_HASSTRINGS as u32
                | WS_VSCROLL,
            KIND,
        );
        SetWindowTheme(self.kind, wide("DarkMode_Explorer").as_ptr(), null());
        SetWindowSubclass(
            self.kind,
            Some(combo_subclass),
            1,
            self as *mut Self as usize,
        );
        for text in ["파일 + 폴더", "파일", "폴더"] {
            SendMessageW(self.kind, CB_ADDSTRING, 0, wide(text).as_ptr() as isize);
        }
        SendMessageW(
            self.kind,
            CB_SETCURSEL,
            match self.settings.kind {
                EntryKind::All => 0,
                EntryKind::Files => 1,
                EntryKind::Folders => 2,
            },
            0,
        );
        layout.control(
            self,
            "Button",
            "새로고침",
            WS_TABSTOP | BS_OWNERDRAW as u32,
            REFRESH,
        );
        layout.control(
            self,
            "Button",
            "전체 재색인",
            WS_TABSTOP | BS_OWNERDRAW as u32,
            FAST,
        );
        layout.control(
            self,
            "Button",
            "인덱스 메뉴",
            WS_TABSTOP | BS_OWNERDRAW as u32,
            INDEX_MENU,
        );
        layout.control(
            self,
            "Button",
            "설정",
            WS_TABSTOP | BS_OWNERDRAW as u32,
            SETTINGS,
        );
        self.status = layout.control(self, "Static", "인덱스 준비 중", SS_OWNERDRAW, STATUS);
        self.list = layout.control(
            self,
            "SysListView32",
            "",
            WS_TABSTOP
                | LVS_REPORT
                | LVS_OWNERDATA
                | LVS_OWNERDRAWFIXED
                | LVS_SHOWSELALWAYS
                | LVS_EDITLABELS
                | LVS_SHAREIMAGELISTS,
            RESULTS,
        );
        SendMessageW(
            self.list,
            LVM_SETEXTENDEDLISTVIEWSTYLE,
            0,
            (LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER | LVS_EX_LABELTIP) as isize,
        );
        SendMessageW(self.list, LVM_SETTEXTCOLOR, 0, FG as isize);
        SendMessageW(self.list, LVM_SETTEXTBKCOLOR, 0, BG as isize);
        SendMessageW(self.list, LVM_SETBKCOLOR, 0, BG as isize);
        SetWindowTheme(self.list, wide("DarkMode_Explorer").as_ptr(), null());
        let header = SendMessageW(self.list, LVM_GETHEADER, 0, 0) as HWND;
        SetWindowTheme(header, wide("DarkMode_ItemsView").as_ptr(), null());
        SetWindowSubclass(
            self.list,
            Some(list_subclass),
            1,
            self as *mut Self as usize,
        );
        self.accessibility = Some(crate::accessibility::Accessibility::new(self.list as usize));
        let widths = self.column_widths(layout.list_width);
        for (i, title) in COLUMNS.iter().enumerate() {
            let mut text = wide(title);
            let column = LVCOLUMNW {
                mask: LVCF_TEXT | LVCF_WIDTH | LVCF_FMT,
                fmt: if i == 2 { LVCFMT_RIGHT } else { LVCFMT_LEFT },
                cx: widths[i],
                pszText: text.as_mut_ptr(),
                ..zeroed()
            };
            SendMessageW(
                self.list,
                LVM_INSERTCOLUMNW,
                i,
                &column as *const _ as isize,
            );
        }
        Self::dark_title(self.hwnd);
        self.sort_indicator();
        layout.apply(self, true);
    }
    unsafe fn dark_title(hwnd: HWND) {
        let dark: i32 = 1;
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
            &dark as *const _ as _,
            4,
        );
    }
    unsafe fn create_font(height: i32) -> HFONT {
        CreateFontW(
            height,
            0,
            0,
            0,
            FW_NORMAL as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            CLEARTYPE_QUALITY as u32,
            DEFAULT_PITCH as u32,
            wide("맑은 고딕").as_ptr(),
        )
    }
    unsafe fn install_font(&mut self) {
        self.display_rows.fill(None);
        self.recent_viewports.clear();
        let dpi = self.dpi;
        let height = -(self.settings.font_size * dpi as f32 / 72.0).round() as i32;
        let font = Self::create_font(height);
        let old = self.font;
        self.font = font;
        let dc = GetDC(self.hwnd);
        let previous = SelectObject(dc, font);
        let mut metrics = TEXTMETRICW::default();
        GetTextMetricsW(dc, &mut metrics);
        self.advances = text_metrics::Advances::from_dc(dc);
        SelectObject(dc, previous);
        ReleaseDC(self.hwnd, dc);
        self.text_height = metrics.tmHeight.max(-height);
        for hwnd in [
            self.query,
            self.list,
            self.status,
            self.regex,
            self.path,
            self.case,
            self.kind,
        ] {
            if !hwnd.is_null() {
                SendMessageW(hwnd, WM_SETFONT, font as usize, 1);
            }
        }
        for id in [REFRESH, FAST, INDEX_MENU, SETTINGS] {
            let child = GetDlgItem(self.hwnd, id as i32);
            if !child.is_null() {
                SendMessageW(child, WM_SETFONT, font as usize, 1);
            }
        }
        if !self.panel.hwnd.is_null() {
            self.panel
                .set_font(self.settings.font_size, GetDpiForWindow(self.panel.hwnd));
        }
        if !old.is_null() {
            DeleteObject(old);
        }
    }
    unsafe fn toolbar_metrics(&self) -> ([i32; 8], i32) {
        let scale = self.dpi as f32 / 96.0;
        let s = |x: i32| (x as f32 * scale).round() as i32;
        let dc = GetDC(self.hwnd);
        let old = SelectObject(dc, self.font);
        let mut metrics: TEXTMETRICW = zeroed();
        GetTextMetricsW(dc, &mut metrics);
        let widths = [
            ("정규식", 20),
            ("전체 경로", 20),
            ("대소문자", 20),
            ("파일 + 폴더", 44),
            ("새로고침", 26),
            ("전체 재색인", 26),
            ("설정", 26),
            ("인덱스", 30),
        ]
        .map(|(label, extra)| {
            let text = wide(label);
            let mut size: SIZE = zeroed();
            GetTextExtentPoint32W(dc, text.as_ptr(), (text.len() - 1) as i32, &mut size);
            size.cx + s(extra)
        });
        SelectObject(dc, old);
        ReleaseDC(self.hwnd, dc);
        (widths, metrics.tmHeight)
    }
    unsafe fn minimum_window_width(&self) -> i32 {
        let dpi = self.dpi;
        let s = |x: i32| (x as f32 * dpi as f32 / 96.0).round() as i32;
        if self.font.is_null() {
            return s(600);
        }
        let (widths, _) = self.toolbar_metrics();
        let mut rect = RECT {
            right: (widths[3] + widths[6] + widths[7] + s(28 + 9 * 3 + 196)).max(s(600)),
            ..zeroed()
        };
        AdjustWindowRectExForDpi(&mut rect, WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN, 0, 0, dpi);
        rect.right - rect.left
    }
    unsafe fn layout(&mut self) {
        if !self.list.is_null() {
            window_layout::Layout::new(self).apply(self, false);
        }
    }
    unsafe fn initialize(&mut self) {
        let (icon_tx, icon_rx) = mpsc::sync_channel::<String>(64);
        self.icon_tx = icon_tx;
        let icon_events = self.events.clone();
        std::thread::Builder::new()
            .name("shell-icons".into())
            .spawn(move || {
                let com = unsafe { CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) };
                while let Ok(key) = icon_rx.recv() {
                    let directory = key == "<folder>";
                    let lookup = if directory {
                        "folder"
                    } else if key.starts_with('.') {
                        &key
                    } else {
                        "file"
                    };
                    let mut info: SHFILEINFOW = unsafe { zeroed() };
                    let images = unsafe {
                        SHGetFileInfoW(
                            wide(lookup).as_ptr(),
                            if directory {
                                FILE_ATTRIBUTE_DIRECTORY
                            } else {
                                FILE_ATTRIBUTE_NORMAL
                            },
                            &mut info,
                            size_of::<SHFILEINFOW>() as u32,
                            SHGFI_SYSICONINDEX | SHGFI_SMALLICON | SHGFI_USEFILEATTRIBUTES,
                        )
                    };
                    icon_events.send(AppEvent::IconReady {
                        key,
                        icon: if images == 0 { 0 } else { info.iIcon },
                        images: images as isize,
                    });
                }
                if com >= 0 {
                    unsafe {
                        CoUninitialize();
                    }
                }
            })
            .expect("icon worker");
        for key in ["<folder>", "<file>"] {
            self.pending_icons.insert(key.into());
            let _ = self.icon_tx.try_send(key.into());
        }
        let (prepare_tx, prepare_rx) = mpsc::channel::<PrepareRequest>();
        self.prepare_tx = prepare_tx;
        let latest = self.latest_search.clone();
        let tx = self.events.clone();
        std::thread::Builder::new()
            .name("prepare-update".into())
            .spawn(move || {
                background_priority();
                while let Ok(mut request) = prepare_rx.recv() {
                    while let Ok(newest) = prepare_rx.try_recv() {
                        request = newest;
                    }
                    let mut search = request.search;
                    let source = search.engine.clone();
                    if let Some(files) = &request.downloads {
                        // A final rename may have overtaken the snapshot read.
                        // Overlay it on the worker before sorting this query.
                        let mut index = source.index().as_ref().clone();
                        files.apply(&mut index);
                        search.engine = Arc::new(SearchEngine::new(Arc::new(index)));
                    }
                    let stop = SearchStop::new(&latest, search.token);
                    let mut restore = None;
                    let result = background_work(|| {
                        let updated = match &request.previous {
                            Some((engine, rows)) => search.engine.update_order(
                                engine,
                                rows.iter(),
                                rows.len(),
                                &search.query,
                                &search.options,
                                stop,
                            )?,
                            None => None,
                        };
                        let (rows, elapsed) = match updated {
                            Some(updated) => (updated.rows, updated.elapsed_ms),
                            None => InteractiveSearch::default().search(
                                &search.engine,
                                &search.query,
                                &search.options,
                                stop,
                            )?,
                        };
                        stop.check()?;
                        restore = search
                            .restore
                            .as_ref()
                            .map(|view| view.locate(&search.engine, &rows));
                        Ok((rows, elapsed))
                    });
                    if stop.stopped() {
                        continue;
                    }
                    tx.send(AppEvent::Prepared(Box::new(PreparedUpdate {
                        source,
                        downloads: request.downloads,
                        generation: request.generation,
                        revision: search.revision,
                        sequence: search.sequence,
                        engine: search.engine,
                        result,
                        view: search.restore,
                        restore,
                    })));
                }
            })
            .expect("prepare worker");
        let (cache_tx, cache_rx) = mpsc::channel();
        self.cache_tx = cache_tx;
        let tx = self.events.clone();
        self.cache_thread = std::thread::Builder::new()
            .name("cache-writer".into())
            .spawn(move || {
                background_priority();
                run_cache_requests(cache_rx, |index| {
                    if let Err(error) = cache::save(&cache_path(), index) {
                        tx.send(AppEvent::Error(format!("인덱스 저장: {error}")));
                    }
                });
            })
            .ok();
        // The tray registers with Explorer on its own thread. Start opening
        // the index while it does so; queued results are delivered once the
        // window starts its message loop.
        self.start_scan(true, false);

        self.initializing = false;
        if self.settings.check_updates_on_startup {
            SetTimer(self.hwnd, RELEASE_TIMER, 5000, None);
        }
        self.schedule_resident_poll();
        self.update_status();
    }
    unsafe fn start_scan(&mut self, use_cache: bool, rebuild: bool) {
        // Explicit refresh supersedes an automatic startup synchronization.
        KillTimer(self.hwnd, STARTUP_SYNC_TIMER);
        self.startup_sync_pending = false;
        self.start_scan_mode(use_cache, rebuild, false);
    }
    unsafe fn start_scan_mode(&mut self, use_cache: bool, rebuild: bool, background: bool) {
        if !use_cache && (self.resident_active || crate::resident::configured()) {
            self.resident_active = true;
            match crate::resident::request(rebuild) {
                Ok(_) => {
                    self.notice = if rebuild {
                        "백그라운드 전체 재색인을 요청했습니다."
                    } else {
                        "백그라운드 변경분 반영을 요청했습니다."
                    }
                    .into();
                }
                Err(error) => self.notice = error,
            }
            self.poll_resident();
            self.update_status();
            return;
        }
        if self.updating || self.file_operation_in_progress {
            self.refresh_after_operation =
                Some(self.refresh_after_operation.unwrap_or(false) || rebuild);
            self.notice = "진행 중인 파일 작업을 마친 뒤 새로고침합니다.".into();
            self.update_status();
            return;
        }
        self.pending.reset();
        if self.watcher.is_none() {
            self.configure_watcher();
        }
        if self.cache_dirty {
            if let Some(engine) = &self.engine {
                if self
                    .cache_tx
                    .send(CacheRequest::Save(engine.index().clone()))
                    .is_ok()
                {
                    // Include the last ordinary update before the barrier.
                    // Closing during elevation must not queue it again after
                    // the helper has already begun writing its newer cache.
                    self.cache_dirty = false;
                }
            }
        }
        if self.indexing {
            self.cancel.store(true, Ordering::Relaxed);
        }
        self.cancel = Arc::new(AtomicBool::new(false));
        self.generation += 1;
        self.indexing = true;
        self.updating = false;
        EnableWindow(GetDlgItem(self.hwnd, REFRESH as i32), 0);
        EnableWindow(GetDlgItem(self.hwnd, FAST as i32), 0);
        self.index_message = if rebuild {
            "전체 재색인 중 · 관리자 권한 확인"
        } else {
            "변경분 동기화 중 · 관리자 권한 확인"
        }
        .into();
        let cancel = self.cancel.clone();
        let roots = self.settings.roots.clone();
        let excluded_folders = self.settings.excluded_folders.clone();
        let generation = self.generation;
        let tx = self.events.clone();
        let cache_writer = self.cache_tx.clone();
        let watcher_ready = self.watcher.as_ref().map(|watcher| watcher.ready.clone());
        let opening_cache = self.opening_cache.take();
        std::thread::Builder::new()
            .name("indexing".into())
            .spawn(move || {
                if background {
                    background_priority();
                }
                if let Err(error) = wait_for_watcher(watcher_ready.as_deref(), &cancel) {
                    tx.send(AppEvent::Failed { generation, error });
                    return;
                }
                if use_cache && flush_cache_before_fast(&cache_writer, &cancel).is_ok() {
                    let snapshot = match opening_cache.and_then(|ready| ready.recv().ok()) {
                        Some(snapshot) => snapshot,
                        None => CachedSnapshot::open(&roots, &excluded_folders),
                    };
                    if let Some(snapshot) = snapshot {
                        tx.send(snapshot.into_event(generation));
                        return;
                    }
                }
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                let result = flush_cache_before_fast(&cache_writer, &cancel)
                    .and_then(|_| {
                        platform::run_fast_index(
                            &roots,
                            &excluded_folders,
                            &cache_path(),
                            rebuild,
                            background,
                        )
                    })
                    .and_then(|_| {
                        cache::load_with_exclusions(&cache_path(), &roots, &excluded_folders)
                    });
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                match result {
                    Ok(index) => tx.send(AppEvent::Ready {
                        generation,
                        engine: Arc::new(SearchEngine::new(Arc::new(index))),
                        cached: false,
                    }),
                    Err(error) => tx.send(AppEvent::Failed { generation, error }),
                }
            })
            .expect("index worker");
        self.update_status();
    }
    unsafe fn configure_watcher(&mut self) {
        if self.resident_active || crate::resident::configured() {
            self.resident_active = true;
            self.watch_resident_files();
            self.watcher.take();
            self.pending.reset();
            return;
        }
        let previous = self.watcher.take();
        let pending = self.pending.clone();
        let hwnd = self.hwnd as isize;
        let ignored = platform::local_data_dir();
        let watch_roots = self.settings.roots.clone();
        self.pending
            .0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .roots = watch_roots.clone();
        let roots: Vec<String> = self.settings.roots.iter().map(|p| normalized(p)).collect();
        let exclusions = crate::exclusions::FolderExclusions::new(&self.settings.excluded_folders);
        let (stop, stopped) = mpsc::channel();
        let ready = Arc::new(AtomicBool::new(false));
        let worker_ready = ready.clone();
        self.watcher = Some(WatcherHandle { stop, ready });
        let retry = pending.clone();
        let messages = self.events.clone();
        std::thread::Builder::new().name("watcher-owner".into()).spawn(move || {
        // Notification delivery remains prompt; only setup/teardown runs here.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL); }
        let watch_exclusions = exclusions.clone();
        let watcher = RecommendedWatcher::new(
            move |event: notify::Result<Event>| match event {
                Ok(mut event) => {
                    if matches!(event.kind, EventKind::Access(_)) {
                        return;
                    }
                    event
                        .paths
                        .retain(|p| !p.starts_with(&ignored) && !exclusions.matches(p));
                    if !event.need_rescan()
                        && matches!(event.kind,EventKind::Modify(kind) if !matches!(kind,notify::event::ModifyKind::Name(_)))
                    {
                        event.paths.retain(|p| !roots.contains(&normalized(p)));
                    }
                    if event.need_rescan()
                        || matches!(event.kind, EventKind::Any | EventKind::Other)
                        || !event.paths.is_empty()
                    {
                        pending.enqueue(event, hwnd);
                    }
                }
                Err(e) => pending.fail(format!("변경 감지: {e}"), hwnd),
            },
            notify::Config::default(),
        );
        let mut problem = None;
        let watcher = match watcher {
            Ok(mut watcher) => {
                for root in &watch_roots {
                    if watch_exclusions.matches(root) {
                        continue;
                    }
                    if let Err(e) = watcher.watch(root, RecursiveMode::Recursive) {
                        problem = Some(format!("변경 감지: {} · {e}", root.display()));
                    }
                }
                Some(watcher)
            }
            Err(e) => { problem = Some(format!("변경 감지: {e}")); None },
        };
        if let Some(error) = problem {
            retry.fail(error.clone(), hwnd);
            retry.retry_rescan();
            messages.send(AppEvent::Error(format!("{error} · 30초 후 자동 재시도")));
        }
        // Overlap the connections until the replacement is ready. Its scan
        // waits for this flag; setup and notify::Drop never block the UI.
        worker_ready.store(true, Ordering::Release);
        drop(previous);
        let _ = stopped.recv();
        drop(watcher);
        }).expect("watcher owner");
    }
    unsafe fn submit_search(&mut self) {
        self.latest_search.fetch_add(1, Ordering::Relaxed);
        self.enqueue_search();
    }
    unsafe fn enqueue_search(&mut self) {
        crate::diagnostics::download_trace("query", 0);
        self.deferred_empty = None;
        self.settings.query = control_text(self.query);
        if crate::engine::query::calendar(&self.settings.query) {
            self.calendar_day = Some(Local::now().date_naive());
            SetTimer(self.hwnd, CALENDAR_TIMER, 30000, None);
        } else {
            self.calendar_day = None;
        }
        self.settings.match_path = SendMessageW(self.path, BM_GETCHECK, 0, 0) != 0;
        self.settings.case_sensitive = SendMessageW(self.case, BM_GETCHECK, 0, 0) != 0;
        self.settings.mode = input_mode(
            &self.settings.query,
            SendMessageW(self.regex, BM_GETCHECK, 0, 0) != 0,
        );
        self.settings.kind = match SendMessageW(self.kind, CB_GETCURSEL, 0, 0) {
            1 => EntryKind::Files,
            2 => EntryKind::Folders,
            _ => EntryKind::All,
        };
        self.defer_save();
        self.sequence += 1;
        let Some(engine) = self.engine.clone() else {
            return;
        };
        self.searching = true;
        self.notice.clear();
        let options = self.search_options();
        // With a download ready for publication, prepare the user's latest
        // query once on the new rows. Keep the regular search path when a
        // file operation or frozen list prevents publication.
        if self.staged_engine.is_some()
            && (self.staged_downloads || self.downloads_pending())
            && !self.list_frozen
            && !self.drag_active
            && self.rename_target.is_none()
            && !self.file_operation_in_progress
            && !self.context_menu_active
        {
            self.prepare_update();
            return;
        }
        // Only reuse rows from this published generation. Calendar filters,
        // view restoration and index replacement always run on the worker.
        if self.saved_view.is_none()
            && self.staged_engine.is_none()
            && !self.downloads_pending()
            && self.display_revision == self.revision
            && self.rows_current()
            && let Some(rows) = self
                .recent_viewports
                .iter()
                .rev()
                .find(|v| v.query == self.settings.query && v.options == options)
                .and_then(|v| v.order.as_ref()?.get())
        {
            self.present_results(self.sequence, Ok((rows, 0.0)), None);
            self.update_status();
            return;
        }
        let _ = self.search_tx.send(Some(SearchRequest {
            token: self.latest_search.load(Ordering::Relaxed),
            sequence: self.sequence,
            revision: self.revision,
            engine,
            query: self.settings.query.clone(),
            options,
            restore: self
                .saved_view
                .as_ref()
                .filter(|view| view.matches(&self.settings))
                .cloned(),
        }));
        if self.staged_engine.is_some() {
            self.prepare_update();
        }
    }
    fn search_options(&self) -> SearchOptions {
        options_from_settings(&self.settings)
    }
    unsafe fn capture_view(&self) -> Option<SavedView> {
        let engine = self.engine.as_ref()?;
        if !self.rows_current() {
            return None;
        }
        let index = engine.index();
        let target = |position: usize| {
            self.rows.get(position).map(|&row| RowTarget {
                name: index.entry(row as usize).name.to_owned(),
                parent: index.parent_path(row as usize),
            })
        };
        let top = SendMessageW(self.list, LVM_GETTOPINDEX, 0, 0).max(0) as usize;
        let mut selection = Vec::new();
        let mut parents = HashMap::new();
        for item in self.selected_items() {
            if let Some(&row) = self.rows.get(item) {
                let entry = index.entry(row as usize);
                let parent = parents
                    .entry(entry.parent)
                    .or_insert_with(|| index.parent_path(row as usize));
                selection.push(selection_identity(parent, entry.name));
            }
        }
        selection.sort_unstable();
        let mut rect: RECT = zeroed();
        rect.left = LVIR_BOUNDS as i32;
        let row_height = if SendMessageW(
            self.list,
            LVM_GETITEMRECT,
            top,
            &mut rect as *mut _ as isize,
        ) != 0
        {
            (rect.bottom - rect.top).max(1)
        } else {
            22
        };
        Some(SavedView {
            top,
            row_height,
            selected: self.selected().and_then(target),
            selection: selection.into(),
            selection_parents: parents.into_values().collect::<Vec<_>>().into(),
            selection_mark: usize::try_from(SendMessageW(self.list, LVM_GETSELECTIONMARK, 0, 0))
                .ok()
                .and_then(target),
            anchor: if top > 0 { target(top) } else { None },
            settings: self.settings.clone(),
        })
    }
    unsafe fn prepare_update(&mut self) {
        let Some(engine) = self.staged_engine.clone() else {
            return;
        };
        self.prepared_update = None;
        let _ = self.prepare_tx.send(PrepareRequest {
            downloads: self.pending_downloads(),
            generation: self.generation,
            previous: self
                .engine
                .as_ref()
                .filter(|_| self.rows_current() && self.rows_sequence == Some(self.sequence))
                .map(|engine| (engine.clone(), self.rows.clone())),
            search: SearchRequest {
                token: self.latest_search.load(Ordering::Relaxed),
                sequence: self.sequence,
                revision: self.revision,
                engine,
                query: self.settings.query.clone(),
                options: self.search_options(),
                restore: self.capture_view(),
            },
        });
    }
    unsafe fn publish_update(&mut self) {
        if self.rename_target.is_some()
            || self.context_menu_active
            || self.drag_active
            || self.file_operation_in_progress
            || self.list_frozen
        {
            if self.prepared_update.is_some() {
                SetTimer(self.hwnd, CHANGE_TIMER, 100, None);
            }
            return;
        }
        let Some(mut prepared) = self.prepared_update.take() else {
            return;
        };
        if prepared.generation != self.generation
            || prepared.revision != self.revision
            || prepared.sequence != self.sequence
        {
            return;
        }
        // Retry only once if a download landed during the sort. Continuous
        // writes must not prevent publication of a valid view.
        if self.searching
            && prepared.downloads.is_none()
            && prepared.result.as_ref().is_ok_and(|r| r.0.is_empty())
            && self.downloads_pending()
        {
            self.prepare_update();
            return;
        }
        let current_view = self.capture_view();
        if !match (&prepared.view, &current_view) {
            (Some(old), Some(current)) => old.same_selection(current),
            (None, None) => true,
            _ => false,
        } {
            self.prepare_update();
            return;
        }
        // Continuous scrolling must not keep restarting preparation forever.
        // Apply the user's latest scroll delta to the already relocated anchor.
        if let (Some(position), Some(old), Some(current)) =
            (&mut prepared.restore, &prepared.view, &current_view)
        {
            let max_row = prepared
                .result
                .as_ref()
                .map_or(0, |(rows, _)| rows.len().saturating_sub(1));
            position.top = (position.top as i64 + current.top as i64 - old.top as i64)
                .clamp(0, max_row as i64) as usize;
            position.row_height = current.row_height;
        }
        // Old searches, scrolling and file actions stayed live throughout the
        // scan AND the replacement search. Publish matching IDs and rows together.
        let completed = prepared.result.is_ok();
        let (rows, elapsed) = match prepared.result {
            Ok(result) => result,
            Err(error) => {
                self.notice = error;
                (RowOrder::default(), 0.0)
            }
        };
        SendMessageW(self.list, WM_SETREDRAW, 0, 0);
        crate::diagnostics::download_trace("publish", rows.len());
        if let Some(downloads) = prepared.downloads {
            self.displayed_downloads = Some(downloads);
        }
        let old_engine = self.engine.replace(prepared.engine);
        let old_rows = std::mem::replace(&mut self.rows, rows);
        self.accessibility_epoch += 1;
        self.staged_engine = None;
        self.staged_downloads = false;
        self.deferred_empty = None;
        self.revision += 1;
        self.rows_revision = self.revision;
        self.sequence += 1;
        self.latest_search.fetch_add(1, Ordering::Relaxed);
        let _ = self.search_tx.send(None);
        self.rows_sequence = completed.then_some(self.sequence);
        self.update_highlight();
        self.searching = false;
        self.updating = false;
        self.elapsed = elapsed;
        self.display_total = self.engine.as_ref().map_or(0, |e| e.index().len());
        self.index_message = std::mem::take(&mut self.staged_message);
        self.cache_dirty |= self.staged_cache_dirty;
        self.staged_cache_dirty = false;
        SendMessageW(
            self.list,
            LVM_SETITEMCOUNT,
            self.rows.len(),
            (LVSICF_NOINVALIDATEALL | LVSICF_NOSCROLL) as isize,
        );
        self.finish_list_refresh(prepared.restore);
        let _ = self
            .cache_tx
            .send(CacheRequest::Retire(old_engine, old_rows));
        if self.cache_dirty {
            self.schedule_cache();
        }
        self.schedule_startup_sync();
        if !self.pending.is_empty() {
            self.schedule_changes();
        }
        self.update_status();
    }
    unsafe fn submit_automatic_search(&mut self) {
        let notice = std::mem::take(&mut self.notice);
        self.enqueue_search();
        self.notice = notice;
    }
    unsafe fn schedule_startup_sync(&mut self) {
        if !self.startup_sync_pending {
            return;
        }
        if self.resident_active || crate::resident::configured() {
            self.startup_sync_pending = false;
            return;
        }
        if self.startup_sync_pending {
            self.startup_sync_pending = false;
            if self.settings.fast_index {
                SetTimer(self.hwnd, STARTUP_SYNC_TIMER, 1000, None);
            }
        }
    }
    unsafe fn accept_ready(&mut self, engine: Arc<SearchEngine>, cached: bool) {
        self.indexing = false;
        EnableWindow(GetDlgItem(self.hwnd, REFRESH as i32), 1);
        EnableWindow(GetDlgItem(self.hwnd, FAST as i32), 1);
        let message = if cached {
            if cache_path().with_extension("ntfs.bin").is_file() {
                "저장 목록 · 고속 인덱싱으로 변경 동기화"
            } else {
                "저장 목록 · 새로고침으로 변경 동기화"
            }
        } else {
            "인덱스 최신"
        }
        .to_owned();
        self.startup_sync_pending = cached && self.settings.fast_index && !self.resident_active;
        if self.engine.is_some() {
            // This includes the second Ready after automatic startup replay.
            // Keep the displayed snapshot live until its replacement is sorted.
            self.updating = true;
            self.staged_engine = Some(engine);
            self.staged_cache_dirty = false; // The helper already saved it.
            self.staged_message = message;
            self.index_message = "동기화 결과 준비 중 · 기존 목록 검색 가능".into();
            self.prepare_update();
        } else {
            self.index_message = message;
            self.freeze_list();
            self.engine = Some(engine);
            self.revision += 1;
            self.submit_automatic_search();
        }
        if !self.pending.is_empty() {
            self.schedule_changes();
        }
    }
    unsafe fn handle_events(&mut self) {
        self.events.wake_pending.store(false, Ordering::Release);
        let started = Instant::now();
        let mut handled = 0;
        while handled < 32 && started.elapsed() < Duration::from_millis(4) {
            let Ok(event) = self.event_rx.try_recv() else {
                break;
            };
            handled += 1;
            match event {
                AppEvent::Preview(token, item) => self.preview_ready(token, item),
                AppEvent::ResidentWaiting { generation } if generation == self.generation => {
                    self.indexing = false;
                    self.index_message = "백그라운드 초기 인덱스 준비 중".into();
                    EnableWindow(GetDlgItem(self.hwnd, REFRESH as i32), 1);
                    EnableWindow(GetDlgItem(self.hwnd, FAST as i32), 1);
                }
                AppEvent::ResidentUpgraded(result) => {
                    self.resident_installing = false;
                    self.notice = match result {
                        Ok(()) => {
                            format!("앱과 백그라운드 인덱서 v{} 업데이트 완료", updater::VERSION)
                        }
                        Err(err) => err,
                    };
                    self.refresh_indexer_button();
                    self.poll_resident();
                    self.update_status();
                }
                AppEvent::ResidentInstalled(result) => {
                    self.resident_installing = false;
                    self.refresh_indexer_button();
                    self.notice = match result {
                        Ok(()) => {
                            "백그라운드 인덱서 등록 완료 · 초기 준비 후 자동 연결합니다.".into()
                        }
                        Err(error) => error,
                    };
                    self.poll_resident();
                    self.update_status();
                }
                AppEvent::ResidentLoaded {
                    generation,
                    checkpoint,
                    request_id,
                    delta_stamp,
                    downloads,
                    result,
                } => {
                    self.resident_loading = false;
                    if generation == self.generation
                        && request_id >= self.resident_request_barrier
                        && !self.file_operation_in_progress
                        && !self.file_refresh_pending
                        && !self.updating
                    {
                        match result {
                            Ok(view) => {
                                self.resident_checkpoint = checkpoint;
                                self.resident_delta_stamp = delta_stamp;
                                self.staged_downloads = self.engine.is_some()
                                    && downloads.as_ref().is_some_and(|new| {
                                        self.displayed_downloads
                                            .as_ref()
                                            .is_none_or(|old| !Arc::ptr_eq(old, new))
                                    });
                                self.displayed_downloads = downloads;
                                self.live_revision = view.live_revision;
                                self.resident_base = Some(view.service);
                                self.accept_ready(view.engine, false);
                                self.index_message = "백그라운드 동기화 · 최신 목록 반영".into();
                            }
                            Err(error) => self.notice = format!("백그라운드 목록 읽기: {error}"),
                        }
                    }
                }
                AppEvent::Ready {
                    generation,
                    engine,
                    cached,
                } if generation == self.generation => {
                    self.accept_ready(engine, cached);
                }
                AppEvent::Failed { generation, error } if generation == self.generation => {
                    self.indexing = false;
                    EnableWindow(GetDlgItem(self.hwnd, REFRESH as i32), 1);
                    EnableWindow(GetDlgItem(self.hwnd, FAST as i32), 1);
                    self.notice = format!("인덱싱 실패: {error}");
                    self.abort_list_refresh();
                    if !self.pending.is_empty() {
                        self.schedule_changes();
                    }
                }
                AppEvent::Search {
                    sequence,
                    revision,
                    result,
                    restore,
                } if sequence == self.sequence && revision == self.revision => {
                    // A completed download can race a negative result from the
                    // old engine. Give the in-flight view one bounded chance to
                    // answer, without blocking input or waiting for the service.
                    if let Ok((rows, elapsed)) = &result
                        && rows.is_empty()
                        && !self.list_frozen
                        && (self.staged_downloads || self.downloads_pending())
                        && SetTimer(self.hwnd, DOWNLOAD_RETRY_TIMER, 120, None) != 0
                    {
                        self.deferred_empty = Some((sequence, *elapsed, restore));
                        self.poll_resident();
                    } else {
                        self.present_results(sequence, result, restore);
                    }
                }
                AppEvent::Updated {
                    generation,
                    revision,
                    result,
                    changed,
                    failed_refresh,
                } if generation == self.generation && revision == self.revision => {
                    if self.full_recovery {
                        self.pending.recovery_finished();
                        self.full_recovery = false;
                    }
                    if failed_refresh && self.file_refresh_pending {
                        self.discard_cache_on_exit = true;
                    }
                    match result {
                        Ok(engine) => {
                            if changed {
                                self.staged_engine = Some(engine);
                                self.staged_cache_dirty = true;
                                self.staged_message = "인덱스 최신".into();
                                self.index_message =
                                    "새 검색 결과 준비 중 · 기존 목록 검색 가능".into();
                                self.prepare_update();
                            } else {
                                self.updating = false;
                                self.index_message = "인덱스 최신".into();
                            }
                        }
                        Err(error) => {
                            self.updating = false;
                            self.notice = format!("변경 반영: {error} · 30초 후 자동 재시도");
                            self.abort_list_refresh();
                            self.pending.retry_rescan();
                            if self.file_refresh_pending {
                                self.discard_cache_on_exit = true;
                                self.file_refresh_pending = false;
                            }
                        }
                    }
                    if !self.pending.is_empty() {
                        self.schedule_changes();
                    }
                }
                AppEvent::Prepared(prepared)
                    if prepared.generation == self.generation
                        && prepared.revision == self.revision
                        && prepared.sequence == self.sequence
                        && self
                            .staged_engine
                            .as_ref()
                            .is_some_and(|engine| Arc::ptr_eq(engine, &prepared.source)) =>
                {
                    self.prepared_update = Some(prepared);
                    self.publish_update();
                }
                AppEvent::UpdateProgress {
                    generation,
                    revision,
                    entries,
                } if generation == self.generation
                    && revision == self.revision
                    && self.updating =>
                {
                    self.index_message = format!(
                        "{} · {entries}개 확인 · 기존 목록 검색 가능",
                        self.recovery_label
                    );
                }
                AppEvent::IconReady { key, icon, images } => {
                    self.pending_icons.remove(&key);
                    if self.icons.len() < 2048 {
                        self.icons.insert(key, icon);
                        // Fast scrolling can fill the bounded Shell queue.
                        // Retry only rows whose request did not fit.
                        for row in self.display_rows.iter().flatten() {
                            if let RowIcon::Shell(key) = &row.icon {
                                if !self.icons.contains_key(key)
                                    && !self.pending_icons.contains(key)
                                {
                                    if self.icon_tx.try_send(key.clone()).is_err() {
                                        break;
                                    }
                                    self.pending_icons.insert(key.clone());
                                }
                            }
                        }
                    }
                    if images != 0 && self.icon_list == 0 {
                        self.icon_list = images;
                        SendMessageW(self.list, LVM_SETIMAGELIST, LVSIL_SMALL as usize, images);
                    }
                    // Only the icon in the name column changed. Keep formatted
                    // dates, paths and match spans for rows already on screen.
                    let mut column: RECT = zeroed();
                    let header = SendMessageW(self.list, LVM_GETHEADER, 0, 0) as HWND;
                    if SendMessageW(header, HDM_GETITEMRECT, 0, &mut column as *mut _ as isize) != 0
                    {
                        MapWindowPoints(header, self.list, (&mut column as *mut RECT).cast(), 2);
                        let mut client: RECT = zeroed();
                        GetClientRect(self.list, &mut client);
                        column.top = self.header_height();
                        column.bottom = client.bottom;
                        InvalidateRect(self.list, &column, 0);
                    }
                }
                AppEvent::Deleted { paths, result } => {
                    self.file_operation_in_progress = false;
                    self.file_refresh_pending = true;
                    self.notice = match result {
                        Ok(true) => format!("삭제 완료 · {}개 항목", paths.len()),
                        Ok(false) => "삭제를 취소했습니다.".into(),
                        Err(error) => format!("삭제 실패: {error}"),
                    };
                    // Reconcile even a cancelled/failed folder operation: some
                    // children may already have been removed before it stopped.
                    for path in paths {
                        self.pending.enqueue(
                            Event::new(EventKind::Remove(notify::event::RemoveKind::Any))
                                .add_path(PathBuf::from(path)),
                            self.hwnd as isize,
                        );
                    }
                    self.schedule_changes();
                }
                AppEvent::Pasted(outcome) => {
                    self.file_operation_in_progress = false;
                    self.notice = match outcome.completed {
                        Ok(true) => "파일 붙여넣기 완료".into(),
                        Ok(false) => "붙여넣기를 취소했습니다.".into(),
                        Err(error) => error,
                    };
                    if !outcome.attempted {
                        // An empty/changed clipboard or rejected destination
                        // changed no files, so there is no folder to rescan.
                        continue;
                    }
                    self.file_refresh_pending = true;
                    // The operation may have stopped after moving some items.
                    // Reconcile both ends, including the case where watchers
                    // were stopped by an exit request during the operation.
                    for source in &outcome.sources {
                        self.pending.enqueue(
                            Event::new(EventKind::Remove(notify::event::RemoveKind::Any))
                                .add_path(source.clone()),
                            self.hwnd as isize,
                        );
                        if let Some(name) = source.file_name() {
                            self.pending.enqueue(
                                Event::new(EventKind::Create(notify::event::CreateKind::Any))
                                    .add_path(outcome.destination.join(name)),
                                self.hwnd as isize,
                            );
                        }
                    }
                    if !self
                        .settings
                        .roots
                        .iter()
                        .any(|root| normalized(root) == normalized(&outcome.destination))
                    {
                        self.pending.enqueue(
                            Event::new(EventKind::Modify(notify::event::ModifyKind::Name(
                                notify::event::RenameMode::Any,
                            )))
                            .add_path(outcome.destination),
                            self.hwnd as isize,
                        );
                    }
                    self.schedule_changes();
                }
                AppEvent::ReleaseChecked { manual, result } => {
                    self.release_busy = false;
                    match result {
                        Ok(Some(release)) => {
                            self.release_text = format!("새 버전 v{} 사용 가능", release.version);
                            self.notice = format!(
                                "새 버전 v{}가 있습니다. 설정에서 업데이트하세요.",
                                release.version
                            );
                            self.available_release = Some(release);
                            self.refresh_release_controls();
                            if manual {
                                self.download_release();
                            }
                        }
                        Ok(None) => {
                            self.release_text =
                                format!("현재 v{} · 최신 버전입니다", updater::VERSION)
                        }
                        Err(error) => {
                            self.release_text = format!("현재 v{} · 확인 실패", updater::VERSION);
                            if manual {
                                self.release_error(&error);
                            }
                        }
                    }
                    self.refresh_release_controls();
                }
                AppEvent::ReleaseDownloaded(result) => {
                    self.release_busy = false;
                    match result {
                        Ok(staged) => {
                            self.staged_release = Some(staged);
                            self.release_text = "다운로드 완료 · 설치 준비됨".into();
                            self.install_release();
                        }
                        Err(error) => {
                            self.release_text = "다운로드 실패 · 다시 시도하세요".into();
                            self.release_error(&error);
                        }
                    }
                    self.refresh_release_controls();
                }
                AppEvent::Error(error) => self.notice = error,
                _ => {}
            }
        }
        if handled == 32 || started.elapsed() >= Duration::from_millis(4) {
            self.events.wake();
        }
        if handled > 0 {
            self.update_status();
        }
        if !self.updating
            && !self.indexing
            && !self.file_operation_in_progress
            && !self.exit_after_file_operation
        {
            if let Some(rebuild) = self.refresh_after_operation.take() {
                self.start_scan(false, rebuild);
            }
        }
        self.finish_file_refresh();
        if self
            .resident_watch
            .as_ref()
            .is_some_and(|w| w.dirty.load(Ordering::Acquire))
            && self.can_read_resident()
            && IsWindowVisible(self.hwnd) != 0
            && IsIconic(self.hwnd) == 0
        {
            self.poll_resident();
        }
    }
    unsafe fn finish_file_refresh(&mut self) {
        if self.file_operation_in_progress || self.indexing || self.updating || self.list_frozen {
            return;
        }
        if self.file_refresh_pending && self.pending.is_empty() {
            self.file_refresh_pending = false;
            if self.resident_active {
                if let Ok(id) = crate::resident::request(false) {
                    self.resident_request_barrier = id;
                }
            }
        }
        if self.exit_after_file_operation {
            if self.file_refresh_pending {
                self.apply_pending();
                if !self.updating && self.pending.is_empty() {
                    self.file_refresh_pending = false;
                }
            }
            if !self.file_refresh_pending {
                self.request_exit();
            }
        }
    }
    fn rows_current(&self) -> bool {
        !self.list_frozen && self.rows_revision == self.revision && self.engine.is_some()
    }
    unsafe fn freeze_list(&mut self) {
        if self.list_frozen || self.rows.is_empty() {
            return;
        }
        let Some(engine) = &self.engine else {
            return;
        };
        if self.rows_revision != self.revision {
            return;
        }
        let target = |position: usize| {
            self.rows.get(position).and_then(|&row| {
                if row as usize >= engine.index().len() {
                    return None;
                }
                let entry = engine.index().entry(row as usize);
                Some(RowTarget {
                    name: entry.name.to_string(),
                    parent: engine.index().parent_path(row as usize),
                })
            })
        };
        let top = SendMessageW(self.list, LVM_GETTOPINDEX, 0, 0).max(0) as usize;
        let selected = self.selected();
        let mut selection = Vec::new();
        let mut parents = HashMap::new();
        for item in self.selected_items() {
            if let Some(&row) = self.rows.get(item) {
                let entry = engine.index().entry(row as usize);
                let parent = parents
                    .entry(entry.parent)
                    .or_insert_with(|| engine.index().parent_path(row as usize));
                selection.push(selection_identity(parent, entry.name));
            }
        }
        selection.sort_unstable();
        let mut copies = FrozenCopies::default();
        let visible = SendMessageW(self.list, LVM_GETCOUNTPERPAGE, 0, 0).max(1) as usize + 2;
        let end = top
            .saturating_add(visible.min(MAX_FROZEN_COPY_PATHS - 1))
            .min(self.rows.len());
        for item in selected.into_iter().chain(top..end) {
            let row = self.rows[item] as usize;
            if row < engine.index().len() {
                if let Some(row) = CachedRow::capture(engine.index(), row) {
                    if !copies.insert(item, row) {
                        break;
                    }
                }
            }
        }
        let mut rect: RECT = zeroed();
        rect.left = LVIR_BOUNDS as i32;
        let row_height = if SendMessageW(
            self.list,
            LVM_GETITEMRECT,
            top,
            &mut rect as *mut _ as isize,
        ) != 0
        {
            (rect.bottom - rect.top).max(1)
        } else {
            22
        };
        self.saved_view = Some(SavedView {
            top,
            row_height,
            selected: selected.and_then(target),
            selection: selection.into(),
            selection_parents: parents.into_values().collect::<Vec<_>>().into(),
            selection_mark: usize::try_from(SendMessageW(self.list, LVM_GETSELECTIONMARK, 0, 0))
                .ok()
                .and_then(target),
            anchor: if top > 0 { target(top) } else { None },
            settings: self.settings.clone(),
        });
        self.display_total = engine.index().len();
        for row in copies.paths.values_mut() {
            row.icon = self.row_icon(&row.text[0], row.is_dir).index(&self.icons);
        }
        self.frozen_copies = copies;
        self.list_frozen = true;
    }
    unsafe fn present_results(
        &mut self,
        sequence: u64,
        result: Result<(RowOrder, f64), String>,
        restore: Option<ViewPosition>,
    ) {
        self.searching = false;
        self.update_highlight();
        self.rows_sequence = result.is_ok().then_some(sequence);
        let simple = restore.is_none()
            && !self.list_frozen
            && SendMessageW(self.list, LVM_GETSELECTEDCOUNT, 0, 0) == 0
            && SendMessageW(
                self.list,
                LVM_GETNEXTITEM,
                usize::MAX,
                LVNI_FOCUSED as isize,
            ) < 0
            && SendMessageW(self.list, LVM_GETTOPINDEX, 0, 0) == 0;
        if !simple {
            SendMessageW(self.list, WM_SETREDRAW, 0, 0);
        }
        let old_count = self.rows.len();
        crate::diagnostics::download_trace("search", result.as_ref().map_or(0, |r| r.0.len()));
        match result {
            Ok((rows, elapsed)) => {
                self.rows = rows;
                self.elapsed = elapsed;
            }
            Err(error) => {
                self.rows = RowOrder::default();
                self.notice = error;
            }
        }
        self.accessibility_epoch += 1;
        self.rows_revision = self.revision;
        self.display_total = self
            .engine
            .as_ref()
            .map_or(self.display_total, |engine| engine.index().len());
        if !simple || old_count != self.rows.len() {
            SendMessageW(
                self.list,
                LVM_SETITEMCOUNT,
                self.rows.len(),
                (LVSICF_NOINVALIDATEALL | LVSICF_NOSCROLL) as isize,
            );
        }
        self.pending_body_paint = simple && !self.rows.is_empty() && row_bitmap::MAX_LINES > 0;
        if simple {
            SetTimer(self.hwnd, ACCESSIBILITY_TIMER, 50, None);
            // A search does not change header cells. Repainting
            // them for every keystroke is expensive at high DPI.
            let mut body = RECT::default();
            GetClientRect(self.list, &mut body);
            body.top = self.header_height();
            RedrawWindow(
                self.list,
                &body,
                null_mut(),
                RDW_INVALIDATE | RDW_NOCHILDREN,
            );
            // Only flush a simple first page when input is caught up. Leave
            // queued edits, drag, rename and hidden windows to the normal
            // coalesced paint pass. The native list retains input ownership.
            if self.pending_body_paint
                && !self.drag_active
                && self.rename_target.is_none()
                && IsWindowVisible(self.list) != 0
                && IsIconic(self.hwnd) == 0
                && GetInputState() == 0
            {
                UpdateWindow(self.list);
            }
        } else {
            self.finish_list_refresh(restore);
        }
        self.schedule_startup_sync();
    }
    fn update_highlight(&mut self) {
        let key = (self.settings.query.clone(), self.search_options());
        if self.display_revision != self.revision || self.list_frozen {
            self.display_rows.fill(None);
            self.recent_viewports.clear();
            self.display_key = None;
            self.display_revision = self.revision;
        }
        if self.display_key.as_ref() == Some(&key) {
            return;
        }
        let mut cells = self
            .recent_viewports
            .iter()
            .position(|p| p.query == key.0 && p.options == key.1)
            .and_then(|i| self.recent_viewports.remove(i))
            .map_or_else(|| [const { None }; 128], |p| p.cells);
        std::mem::swap(&mut self.display_rows, &mut cells);
        if let Some((query, options)) = self.display_key.replace(key) {
            let bytes = size_of::<SavedViewport>()
                + query.capacity()
                + cells
                    .iter()
                    .flatten()
                    .map(|r| r.allocated_bytes())
                    .sum::<usize>();
            self.recent_viewports.push_back(SavedViewport {
                order: (self.rows_sequence.is_some()
                    && self.rows_current()
                    && !crate::engine::query::calendar(&query))
                .then(|| self.rows.weak()),
                query,
                options,
                cells,
                bytes,
            });
            let mut total: usize = self.recent_viewports.iter().map(|p| p.bytes).sum();
            while total > VIEWPORT_CACHE_BYTES || self.recent_viewports.len() > 24 {
                total -= self.recent_viewports.pop_front().unwrap().bytes;
            }
        }
        self.highlighter = crate::highlight::Highlighter::new(
            &self.settings.query,
            self.settings.mode,
            self.settings.case_sensitive,
        );
        self.highlight_path = self.settings.match_path;
    }
    unsafe fn finish_list_refresh(&mut self, restore: Option<ViewPosition>) {
        SetTimer(self.hwnd, ACCESSIBILITY_TIMER, 50, None);
        SendMessageW(self.list, WM_SETREDRAW, 0, 0);
        let clear = LVITEMW {
            stateMask: LVIS_SELECTED | LVIS_FOCUSED,
            state: 0,
            ..zeroed()
        };
        SendMessageW(
            self.list,
            LVM_SETITEMSTATE,
            usize::MAX,
            &clear as *const _ as isize,
        );
        if let Some(view) = restore.as_ref() {
            SendMessageW(
                self.list,
                LVM_SETSELECTIONMARK,
                0,
                view.selection_mark
                    .or(view.selected)
                    .map_or(-1, |i| i as isize),
            );
            let state = LVITEMW {
                stateMask: LVIS_SELECTED,
                state: LVIS_SELECTED,
                ..zeroed()
            };
            if view.selection.len() > self.rows.len() / 2 {
                SendMessageW(
                    self.list,
                    LVM_SETITEMSTATE,
                    usize::MAX,
                    &state as *const _ as isize,
                );
                let mut selected = view.selection.iter().copied().peekable();
                for item in 0..self.rows.len() {
                    if selected.peek() == Some(&item) {
                        selected.next();
                    } else {
                        SendMessageW(
                            self.list,
                            LVM_SETITEMSTATE,
                            item,
                            &clear as *const _ as isize,
                        );
                    }
                }
            } else {
                for &item in &view.selection {
                    if item < self.rows.len() {
                        SendMessageW(
                            self.list,
                            LVM_SETITEMSTATE,
                            item,
                            &state as *const _ as isize,
                        );
                    }
                }
            }
        }
        if let Some(selected) = restore
            .as_ref()
            .and_then(|view| view.selected)
            .filter(|&row| row < self.rows.len())
        {
            let state = LVITEMW {
                stateMask: LVIS_SELECTED | LVIS_FOCUSED,
                state: LVIS_SELECTED | LVIS_FOCUSED,
                ..zeroed()
            };
            SendMessageW(
                self.list,
                LVM_SETITEMSTATE,
                selected,
                &state as *const _ as isize,
            );
        }
        if !self.rows.is_empty() {
            let top = restore
                .as_ref()
                .map_or(0, |view| view.top)
                .min(self.rows.len() - 1);
            SendMessageW(self.list, LVM_ENSUREVISIBLE, top, 0);
            let current = SendMessageW(self.list, LVM_GETTOPINDEX, 0, 0).max(0) as i64;
            let height = restore.as_ref().map_or(22, |view| view.row_height) as i64;
            let offset =
                ((top as i64 - current) * height).clamp(i32::MIN as i64, i32::MAX as i64) as i32;
            if offset != 0 {
                SendMessageW(self.list, LVM_SCROLL, 0, offset as isize);
            }
        }
        self.saved_view = None;
        self.frozen_copies = FrozenCopies::default();
        self.list_frozen = false;
        if IsWindow(self.list) != 0 {
            SendMessageW(self.list, WM_SETREDRAW, 1, 0);
            RedrawWindow(
                self.list,
                null(),
                null_mut(),
                RDW_INVALIDATE | RDW_ALLCHILDREN,
            );
        }
    }
    unsafe fn abort_list_refresh(&mut self) {
        if !self.list_frozen {
            return;
        }
        if self.engine.is_none() || self.rows_revision != self.revision {
            self.rows = RowOrder::default();
            self.rows_sequence = None;
            self.accessibility_epoch += 1;
            self.rows_revision = self.revision;
            SendMessageW(
                self.list,
                LVM_SETITEMCOUNT,
                0,
                (LVSICF_NOSCROLL | LVSICF_NOINVALIDATEALL) as isize,
            );
        }
        self.finish_list_refresh(None);
    }
    unsafe fn apply_pending(&mut self) {
        self.publish_update();
        if self.rename_target.is_some()
            || self.context_menu_active
            || self.drag_active
            || self.file_operation_in_progress
            || self.list_frozen
        {
            SetTimer(self.hwnd, CHANGE_TIMER, 900, None);
            return;
        }
        if self.indexing || self.updating || self.pending.is_empty() {
            return;
        }
        if self.pending.requires_full_scan(&self.settings.roots) {
            let delay = self.pending.full_scan_delay_ms();
            if delay > 1 {
                SetTimer(self.hwnd, CHANGE_TIMER, delay, None);
                return;
            }
        }
        let Some(engine) = self.engine.clone() else {
            return;
        };
        let (events, compacted, reconnect, full) = self.pending.take_work();
        if self.resident_active && (events.is_err() || compacted || full) {
            let _ = crate::resident::request(false);
            self.index_message = "백그라운드 변경분 반영 대기 · 기존 목록 검색 가능".into();
            self.update_status();
            return;
        }
        self.recovery_label = if events.is_err() {
            "전체 범위 복구 중"
        } else if compacted || full {
            "변경 폴더 확인 중"
        } else {
            "변경분 반영 중"
        };
        crate::diagnostics::record(
            &platform::local_data_dir(),
            "watcher_update",
            serde_json::json!({"mode":self.recovery_label,"compacted":compacted,"full":full,"reconnect":reconnect,"reason":events.as_ref().err(),"events":events.as_ref().map_or(0,Vec::len)}),
        );
        self.full_recovery = full;
        if reconnect {
            // Reattach failed/overflowed watchers before the scan so changes
            // arriving during recovery cannot fall through an unwatched gap.
            self.configure_watcher();
        }
        self.updating = true;
        self.index_message = format!("{} · 기존 목록 검색 가능", self.recovery_label);
        self.update_status();
        let generation = self.generation;
        let revision = self.revision;
        let tx = self.events.clone();
        let cancel = self.cancel.clone();
        let watcher_ready = self.watcher.as_ref().map(|watcher| watcher.ready.clone());
        std::thread::Builder::new()
            .name("index-update".into())
            .spawn(move || {
                background_priority();
                let result = wait_for_watcher(watcher_ready.as_deref(), &cancel).and_then(|_| {
                    background_work(|| {
                        refresh_snapshot(engine, events, &cancel, |progress| {
                            tx.send(AppEvent::UpdateProgress {
                                generation,
                                revision,
                                entries: progress.entries,
                            });
                        })
                    })
                });
                let changed = result.as_ref().is_ok_and(|(_, changed)| *changed);
                let failed_refresh = result.is_err();
                tx.send(AppEvent::Updated {
                    generation,
                    revision,
                    result: result.map(|(engine, _)| engine),
                    changed,
                    failed_refresh,
                });
            })
            .expect("update worker");
    }
    fn watch_resident_files(&mut self) {
        if self.resident_watch.is_none() {
            self.resident_watch = ResidentWatch::start(self.events.clone());
        }
        let hwnd = self.hwnd as isize;
        self.displayed_downloads = None;
        self.service_read_deferred = false;
        self.live_revision = 0;
        let changed = move || unsafe {
            PostMessageW(hwnd as HWND, LOCAL_FILES_CHANGED, 0, 0);
        };
        self.live_files = crate::live_files::LiveWatch::start(&self.settings, changed);
        self.downloads = crate::downloads::DownloadFolder::for_settings(&self.settings, changed);
    }
    unsafe fn schedule_resident_poll(&self) {
        let visible = IsWindowVisible(self.hwnd) != 0 && IsIconic(self.hwnd) == 0;
        let interval = if self.resident_active && visible && !self.settings.query.is_empty() {
            200
        } else {
            2000
        };
        SetTimer(self.hwnd, RESIDENT_TIMER, interval, None);
    }
    fn pending_downloads(&self) -> Option<Arc<crate::downloads::Listing>> {
        let new = self.downloads.as_ref()?.latest()?;
        self.displayed_downloads
            .as_ref()
            .is_none_or(|old| !Arc::ptr_eq(old, &new))
            .then_some(new)
    }
    fn downloads_pending(&self) -> bool {
        self.pending_downloads().is_some()
    }
    fn can_read_resident(&self) -> bool {
        !self.indexing
            && !self.updating
            && !self.resident_loading
            && !self.file_operation_in_progress
    }
    unsafe fn poll_resident(&mut self) {
        if self.can_read_resident() {
            if let Some(watcher) = &self.resident_watch {
                watcher.dirty.store(false, Ordering::Release);
            }
        }
        if !crate::resident::enabled_for_process() {
            return;
        }
        if !crate::resident::available() {
            if self.resident_active {
                self.index_message = "백그라운드 인덱서 연결 대기 · 저장 목록 검색 가능".into();
                self.update_status();
            }
            return;
        }
        if !self.resident_active {
            self.resident_active = true;
            self.watch_resident_files();
            self.watcher.take();
            self.pending.reset();
            self.startup_sync_pending = false;
            KillTimer(self.hwnd, STARTUP_SYNC_TIMER);
            crate::diagnostics::record(
                &platform::local_data_dir(),
                "resident_connected",
                serde_json::json!({}),
            );
        }
        if IsWindowVisible(self.hwnd) != 0
            && self.resident_request_at.elapsed() >= Duration::from_secs(15)
        {
            crate::resident::viewing();
            self.resident_request_at = Instant::now();
        }
        if !self.can_read_resident() {
            return;
        }
        let Some((directory, manifest)) = crate::resident::manifest() else {
            self.index_message = "백그라운드 초기 인덱스 준비 중 · 저장 목록 검색 가능".into();
            self.update_status();
            return;
        };
        let stamp = crate::resident::delta_stamp(&directory);
        if !manifest.matches(&self.settings.roots, &self.settings.excluded_folders) {
            return;
        }
        let downloads = self.downloads.as_ref().and_then(|d| d.latest());
        let recent = self.live_files.as_ref().map(|w| w.recent.clone());
        let folder_changed = recent
            .as_ref()
            .is_some_and(|r| r.revision() != self.live_revision)
            || match (&downloads, &self.displayed_downloads) {
                (Some(new), Some(old)) => !Arc::ptr_eq(old, new),
                (None, None) => false,
                _ => true,
            };
        let service_changed = manifest.content_checkpoint() != self.resident_checkpoint
            || stamp != self.resident_delta_stamp;
        if !folder_changed && !service_changed {
            return;
        }
        crate::diagnostics::download_trace("read", folder_changed as usize);
        self.resident_loading = true;
        let generation = self.generation;
        let events = self.events.clone();
        // A local save can be applied before loading a new checkpoint.
        // Give an outstanding service update the next turn during sustained writes.
        let folder_first = folder_changed
            && !self.service_read_deferred
            && self.resident_checkpoint != 0
            && self.resident_base.is_some();
        self.service_read_deferred = service_changed && folder_first;
        let checkpoint = if folder_first {
            self.resident_checkpoint
        } else {
            manifest.content_checkpoint()
        };
        let previous = (checkpoint == self.resident_checkpoint)
            .then(|| self.resident_base.clone())
            .flatten();
        let displayed_stamp = self.resident_delta_stamp;
        let request_barrier = self.resident_request_barrier;
        let visible_delta = IsWindowVisible(self.hwnd) != 0 && IsIconic(self.hwnd) == 0;
        std::thread::Builder::new()
            .name("resident-snapshot".into())
            .spawn(move || {
                // A visible window is waiting on this delta. Background-mode
                // I/O can stall it behind an unrelated build or file transfer.
                if visible_delta {
                    SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
                } else {
                    background_priority();
                }
                let loaded = if let Some(base) = previous
                    .as_ref()
                    .filter(|_| folder_first || !service_changed)
                {
                    Ok((base.clone(), displayed_stamp, request_barrier))
                } else {
                    crate::resident::load_view(&directory, &manifest, previous.as_deref())
                        .map(|v| (Arc::new(v.index), v.delta_stamp, v.request_id))
                };
                let request_id = loaded.as_ref().map_or(0, |v| v.2);
                let delta_stamp = loaded.as_ref().ok().and_then(|v| v.1);
                let result = loaded.and_then(|(service, _, _)| {
                    // Never feed speculative folder changes back to the service
                    // reader. Its cumulative delta must start from clean rows.
                    let mut index = service.as_ref().clone();
                    if let Some(files) = &downloads {
                        files.apply(&mut index);
                    }
                    // Resolve the newest path notifications last, against disk.
                    let live_revision = match recent {
                        Some(recent) => recent.apply(&mut index, checkpoint, delta_stamp)?,
                        None => 0,
                    };
                    Ok(ResidentView {
                        service,
                        live_revision,
                        engine: Arc::new(SearchEngine::new(Arc::new(index))),
                    })
                });
                events.send(AppEvent::ResidentLoaded {
                    generation,
                    checkpoint,
                    request_id,
                    delta_stamp,
                    downloads,
                    result,
                });
            })
            .expect("resident reader");
    }
    unsafe fn refresh_indexer_button(&self) {
        if self.settings_window.is_null() {
            return;
        }
        let button = GetDlgItem(self.settings_window, INSTALL_INDEXER as i32);
        let text = if self.resident_installing {
            "인덱서 처리 중…"
        } else if crate::resident::needs_upgrade() {
            "인덱서 업데이트"
        } else if crate::resident::configured() {
            "인덱서 재등록"
        } else {
            "백그라운드 인덱서 등록"
        };
        SetWindowTextW(button, wide(text).as_ptr());
        EnableWindow(button, (!self.resident_installing) as i32);
    }
    unsafe fn upgrade_resident(&mut self, digest: Option<String>) {
        if self.resident_installing {
            return;
        }
        self.resident_installing = true;
        self.refresh_indexer_button();
        self.notice = "백그라운드 인덱서 업데이트 · 관리자 권한 확인".into();
        self.update_status();
        let events = self.events.clone();
        std::thread::spawn(move || {
            events.send(AppEvent::ResidentUpgraded(crate::resident::sync_installed(
                digest.as_deref(),
            )))
        });
    }
    unsafe fn install_resident(&mut self) {
        if self.resident_installing {
            return;
        }
        if crate::resident::needs_upgrade() {
            self.upgrade_resident(None);
            return;
        }
        self.resident_installing = true;
        self.refresh_indexer_button();
        let _ = self.settings.save();
        let events = self.events.clone();
        self.notice = "백그라운드 인덱서 등록 · 관리자 권한 확인".into();
        self.update_status();
        std::thread::spawn(move || {
            events.send(AppEvent::ResidentInstalled(
                crate::resident::install_elevated(false),
            ));
        });
    }
    unsafe fn schedule_cache(&mut self) {
        // A deadline, not a sliding debounce: frequent publications must not
        // postpone persistence indefinitely.
        if !self.cache_save_scheduled {
            self.cache_save_scheduled = SetTimer(
                self.hwnd,
                CACHE_TIMER,
                if self.resident_active { 60000 } else { 15000 },
                None,
            ) != 0;
        }
    }
    unsafe fn save_cache(&mut self) {
        // Ordinary recovery never mutates the published snapshot. Persist it
        // even if another update is in flight, so busy roots cannot starve saves.
        // The elevated indexer still needs its exclusive writer barrier.
        if self.indexing {
            if self.cache_dirty {
                self.schedule_cache();
            }
            return;
        }
        if self.cache_dirty {
            if let Some(engine) = &self.engine {
                let _ = self
                    .cache_tx
                    .send(CacheRequest::Save(engine.index().clone()));
                self.cache_dirty = false;
            }
        }
    }
    unsafe fn command(&mut self, id: usize, notification: u32) {
        if self.initializing {
            return;
        }
        match id {
            QUERY_FRAME if notification == STN_CLICKED => {
                SetFocus(self.query);
            }
            CLEAR_QUERY if notification == BN_CLICKED => {
                SetFocus(self.query);
                // Native edit replacement keeps Ctrl+Z available after a clear.
                SendMessageW(self.query, EM_SETSEL, 0, -1);
                SendMessageW(self.query, EM_REPLACESEL, 1, wide("").as_ptr() as isize);
            }
            QUERY if notification == EN_SETFOCUS || notification == EN_KILLFOCUS => {
                InvalidateRect(self.query_frame, null(), 0);
            }
            QUERY if notification == EN_CHANGE => {
                let was_empty = self.settings.query.is_empty();
                self.submit_search();
                if was_empty != self.settings.query.is_empty() {
                    ShowWindow(
                        self.clear_query,
                        if was_empty { SW_SHOWNA } else { SW_HIDE },
                    );
                }
                if self.resident_active && was_empty && !self.settings.query.is_empty() {
                    SetTimer(self.hwnd, RESIDENT_TIMER, 1, None);
                }
            }
            REGEX | PATH | CASE if notification == BN_CLICKED => self.submit_search(),
            KIND if notification == CBN_SELCHANGE => self.submit_search(),
            REFRESH if notification == BN_CLICKED && !self.indexing => {
                self.start_scan(false, false)
            }
            FAST if notification == BN_CLICKED && !self.indexing => self.start_scan(false, true),
            INDEX_MENU if notification == BN_CLICKED => {
                let menu = CreatePopupMenu();
                if !menu.is_null() {
                    let mut rect = RECT::default();
                    GetWindowRect(GetDlgItem(self.hwnd, INDEX_MENU as i32), &mut rect);
                    for (action, label) in [(REFRESH, "새로고침"), (FAST, "전체 재색인")] {
                        AppendMenuW(
                            menu,
                            MF_STRING | if self.indexing { MF_GRAYED } else { 0 },
                            action,
                            wide(label).as_ptr(),
                        );
                    }
                    let action = TrackPopupMenu(
                        menu,
                        TPM_RETURNCMD | TPM_NONOTIFY | TPM_LEFTALIGN,
                        rect.left,
                        rect.bottom,
                        0,
                        self.hwnd,
                        null(),
                    );
                    DestroyMenu(menu);
                    if matches!(action as usize, REFRESH | FAST) && !self.indexing {
                        self.start_scan(false, action as usize == FAST);
                    }
                }
            }
            SETTINGS if notification == BN_CLICKED => self.show_settings(),
            _ => {}
        }
    }
    fn display_row(&mut self, item: usize) -> Option<Rc<DisplayRow>> {
        if !self.list_frozen && !self.rows_current() {
            return None;
        }
        let slot = item % self.display_rows.len();
        let source_row = if self.list_frozen {
            None
        } else {
            Some(*self.rows.get(item)?)
        };
        if let Some(row) = &self.display_rows[slot]
            && row.item == item
            && row.source_row == source_row
            && (!self.list_frozen || row.epoch == self.accessibility_epoch)
            && row.frozen == self.list_frozen
        {
            return Some(Rc::clone(row));
        }
        let (text, icon) = if self.list_frozen {
            let row = self.frozen_copies.paths.get(&item)?;
            (row.text.clone(), RowIcon::Frozen(row.icon))
        } else {
            let row = source_row? as usize;
            let index = self.engine.as_ref()?.index();
            if row >= index.len() {
                return None;
            }
            let text = row_text(index, row);
            let dir = index.entry(row).is_dir;
            let icon = self.row_icon(&text[0], dir);
            (text, icon)
        };
        let matches = self
            .highlighter
            .row_spans(&text[0], &text[1], self.highlight_path);
        let text = text.map(|value| value.encode_utf16().collect::<Vec<_>>());
        // Shared folders, dates and unchanged spans need no new GDI measurements.
        // Clone only the layout, never hold references to an older viewport.
        let previous = self
            .recent_viewports
            .back()
            .and_then(|p| p.cells[slot].as_deref());
        let neighbor = item
            .checked_sub(1)
            .and_then(|i| self.display_rows[i % self.display_rows.len()].as_deref());
        let labels = std::array::from_fn(|i| {
            let layout = [previous, neighbor]
                .into_iter()
                .flatten()
                .find_map(|other| {
                    if other.text[i] == text[i] && matches.get(i) == other.matches.get(i) {
                        other.labels[i].borrow().clone()
                    } else {
                        None
                    }
                });
            RefCell::new(layout)
        });
        let row = Rc::new(DisplayRow {
            item,
            source_row,
            epoch: self.accessibility_epoch,
            frozen: self.list_frozen,
            text,
            matches,
            labels,
            image: RefCell::default(),
            icon,
        });
        self.display_rows[slot] = Some(Rc::clone(&row));
        Some(row)
    }
    unsafe fn notify(&mut self, l: LPARAM) -> LRESULT {
        let header = &*(l as *const NMHDR);
        if header.hwndFrom != self.list {
            return 0;
        }
        match header.code {
            LVN_GETDISPINFOW => {
                let display = &mut *(l as *mut NMLVDISPINFOW);
                let row = self.display_row(display.item.iItem as usize);
                if display.item.mask & LVIF_TEXT != 0 {
                    let text = row
                        .as_ref()
                        .and_then(|row| row.text.get(display.item.iSubItem as usize))
                        .map_or(&[][..], Vec::as_slice);
                    write_text(display.item.pszText, display.item.cchTextMax, text);
                }
                if display.item.mask & LVIF_IMAGE != 0 {
                    display.item.iImage = row.map_or(0, |row| row.icon.index(&self.icons));
                }
                0
            }
            LVN_COLUMNCLICK => {
                let notification = &*(l as *const NMLISTVIEW);
                let field = match notification.iSubItem {
                    0 => SortField::Name,
                    1 => SortField::Path,
                    2 => SortField::Size,
                    3 => SortField::Created,
                    _ => SortField::Modified,
                };
                if self.settings.sort == field {
                    self.settings.descending = !self.settings.descending;
                } else {
                    self.settings.sort = field;
                    self.settings.descending = matches!(
                        field,
                        SortField::Size | SortField::Created | SortField::Modified
                    );
                }
                self.sort_indicator();
                self.submit_search();
                0
            }
            LVN_ITEMCHANGED | LVN_ODSTATECHANGED => {
                SetTimer(self.hwnd, ACCESSIBILITY_TIMER, 50, None);
                if !self.list_frozen {
                    self.update_status();
                }
                0
            }
            NM_CLICK => {
                let n = &*(l as *const NMITEMACTIVATE);
                if n.iItem >= 0
                    && GetKeyState(VK_CONTROL as i32) >= 0
                    && GetKeyState(VK_SHIFT as i32) >= 0
                    && SendMessageW(self.list, LVM_GETSELECTEDCOUNT, 0, 0) <= 1
                {
                    self.copy(n.iItem as usize, false);
                }
                0
            }
            NM_DBLCLK => {
                let n = &*(l as *const NMITEMACTIVATE);
                if n.iItem >= 0 {
                    match n.iSubItem {
                        0 => self.open(n.iItem as usize, false),
                        1 => self.open_parent(n.iItem as usize),
                        _ => {}
                    }
                }
                0
            }
            NM_RCLICK => {
                self.context_menu();
                0
            }
            LVN_BEGINDRAG => {
                let notification = &*(l as *const NMLISTVIEW);
                if notification.iItem >= 0 {
                    self.drag_files();
                }
                0
            }
            LVN_BEGINLABELEDITW => {
                if self.indexing || self.updating || !self.rows_current() {
                    return 1;
                }
                let notification = &*(l as *const NMLVDISPINFOW);
                if self.rename_target.is_none() {
                    self.rename_target = self.result_path(notification.item.iItem as usize);
                }
                self.rename_target.is_none() as isize
            }
            LVN_ENDLABELEDITW => {
                let notification = &*(l as *const NMLVDISPINFOW);
                let original = self.rename_target.take();
                if let Some(original) = original {
                    if !notification.item.pszText.is_null() {
                        let mut length = 0;
                        while length < 32768 && *notification.item.pszText.add(length) != 0 {
                            length += 1;
                        }
                        let name = String::from_utf16_lossy(std::slice::from_raw_parts(
                            notification.item.pszText,
                            length,
                        ));
                        self.rename_file(&original, &name);
                    }
                }
                if !self.pending.is_empty() {
                    SetTimer(self.hwnd, CHANGE_TIMER, 1, None);
                }
                // Text comes from the index; its change notification repaints
                // the row after a successful filesystem operation.
                0
            }
            NM_CUSTOMDRAW => {
                let draw = &*(l as *const NMLVCUSTOMDRAW);
                match draw.nmcd.dwDrawStage {
                    CDDS_PREPAINT if self.paint_first_page(draw.nmcd.hdc) => {
                        CDRF_SKIPDEFAULT as isize
                    }
                    CDDS_PREPAINT => CDRF_NOTIFYPOSTPAINT as isize,
                    CDDS_POSTPAINT => {
                        self.draw_list_tail(draw.nmcd.hdc);
                        CDRF_DODEFAULT as isize
                    }
                    _ => CDRF_DODEFAULT as isize,
                }
            }
            _ => 0,
        }
    }

    // Batch the first page while scrolling, selection and editing stay native.
    unsafe fn paint_first_page(&mut self, dc: HDC) -> bool {
        // The control continues to own header, scrollbars, selection and UIA.
        let Some((widths, width)) = self.paint_columns else {
            return false;
        };
        if self.rows.is_empty()
            || !self.rows_current()
            || self.drag_active
            || self.rename_target.is_some()
            || self.display_revision != self.revision
            || SendMessageW(self.list, LVM_GETTOPINDEX, 0, 0) != 0
            || SendMessageW(self.list, LVM_GETSELECTEDCOUNT, 0, 0) != 0
            || SendMessageW(
                self.list,
                LVM_GETNEXTITEM,
                usize::MAX,
                LVNI_FOCUSED as isize,
            ) >= 0
        {
            return false;
        }
        let mut first = RECT {
            left: LVIR_BOUNDS as i32,
            ..Default::default()
        };
        if SendMessageW(self.list, LVM_GETITEMRECT, 0, &mut first as *mut _ as isize) == 0
            || first.left != 0
        {
            return false;
        }
        let mut area = RECT::default();
        GetClientRect(self.list, &mut area);
        let height = first.bottom - first.top;
        if height <= 0 || first.top < 0 || area.bottom <= first.top {
            return false;
        }
        let count = self
            .rows
            .len()
            .min(((area.bottom - first.top + height - 1) / height) as usize);
        if count > self.display_rows.len() || count > row_bitmap::MAX_LINES {
            return false;
        }
        let mut clip = RECT::default();
        GetClipBox(dc, &mut clip);
        let mut lines = Vec::with_capacity(count);
        for i in 0..count {
            let top = first.top + i as i32 * height;
            if top >= clip.bottom || top + height <= clip.top {
                continue;
            }
            let Some(row) = self.display_row(i) else {
                return false;
            };
            let key = row_bitmap::LineKey {
                widths,
                width,
                height,
                icon: (self.icon_list != 0).then(|| row.icon.index(&self.icons)),
            };
            lines.push((top, row, key));
        }
        let mut surface = self.paint_surface.take();
        let painted =
            row_bitmap::Surface::page(&mut surface, dc, &lines, |dc, bounds, row, key| {
                self.paint_cells(dc, bounds, row, key, false)
            });
        self.paint_surface = surface;
        if !painted {
            return false;
        }
        self.draw_list_tail(dc);
        true
    }
    unsafe fn column_geometry(&self) -> ([i32; 5], i32) {
        let mut client = RECT::default();
        GetClientRect(self.list, &mut client);
        (
            std::array::from_fn(|i| SendMessageW(self.list, LVM_GETCOLUMNWIDTH, i, 0) as i32),
            client.right,
        )
    }
    unsafe fn draw_result(&mut self, draw: &DRAWITEMSTRUCT) {
        let item = draw.itemID as usize;
        let Some(row) = self.display_row(item) else {
            return;
        };
        let dc = draw.hDC;
        let bounds = draw.rcItem;
        let selected = draw.itemState & ODS_SELECTED != 0;
        let (widths, width) = self.paint_columns.unwrap_or_else(|| self.column_geometry());
        let geometry = row_bitmap::LineKey {
            widths,
            width,
            height: bounds.bottom - bounds.top,
            icon: (self.icon_list != 0).then(|| row.icon.index(&self.icons)),
        };
        // Selection and focus are native live state. Never bake either into a
        // cached result or retain an image for a frozen/replaced index.
        let cached =
            if !selected && !self.list_frozen && bounds.left == 0 && item < row_bitmap::MAX_LINES {
                let mut surface = self.paint_surface.take();
                let painted = row_bitmap::Surface::draw(
                    &mut surface,
                    &mut row.image.borrow_mut(),
                    geometry,
                    dc,
                    bounds.top,
                    |dc, rect| self.paint_cells(dc, rect, &row, geometry, false),
                );
                self.paint_surface = surface;
                painted
            } else {
                false
            };
        if !cached {
            self.paint_cells(dc, bounds, &row, geometry, selected);
        }
        if draw.itemState & (ODS_FOCUS | ODS_NOFOCUSRECT) == ODS_FOCUS {
            DrawFocusRect(dc, &bounds);
        }
    }
    unsafe fn paint_cells(
        &self,
        dc: HDC,
        bounds: RECT,
        row: &DisplayRow,
        geometry: row_bitmap::LineKey,
        selected: bool,
    ) {
        let saved = SaveDC(dc);
        let item = row.item;
        let background = if selected {
            SELECTION
        } else if item % 2 == 0 {
            BG
        } else {
            STRIPE
        };
        let mut clip = RECT::default();
        GetClipBox(dc, &mut clip);
        let stripe = RECT {
            right: clip.right.max(bounds.right),
            ..bounds
        };
        search_chrome::fill(dc, &stripe, background);
        if selected {
            search_chrome::fill(
                dc,
                &RECT {
                    right: stripe.left + self.px(3),
                    ..stripe
                },
                ACCENT,
            );
        }
        SelectObject(dc, self.font);
        SetBkMode(dc, TRANSPARENT as i32);
        let pad = (7 * self.dpi / 96) as i32;
        let mut cell = bounds;
        for (column, width) in geometry.widths.into_iter().enumerate() {
            cell.right = cell.left + width;
            if cell.left >= clip.right {
                break;
            }
            if cell.right > clip.left && cell.right > cell.left {
                let mut label = cell;
                label.left += pad;
                label.right -= pad;
                if column == 0
                    && let Some(icon) = geometry.icon
                {
                    let (mut cx, mut cy) = (0, 0);
                    ImageList_GetIconSize(self.icon_list as _, &mut cx, &mut cy);
                    if label.left + cx <= cell.right {
                        ImageList_Draw(
                            self.icon_list as _,
                            icon,
                            dc,
                            label.left,
                            cell.top + (cell.bottom - cell.top - cy) / 2,
                            ILD_TRANSPARENT,
                        );
                    }
                    label.left += cx + pad;
                }
                if label.right > label.left {
                    SetTextColor(dc, if column == 0 || selected { FG } else { MUTED });
                    self.draw_result_label(dc, label, row, column);
                }
            }
            cell.left = cell.right;
        }
        RestoreDC(dc, saved);
    }
    unsafe fn draw_result_label(&self, dc: HDC, mut label: RECT, row: &DisplayRow, column: usize) {
        let original = &row.text[column];
        if original.is_empty() {
            return;
        }
        // ExtTextOutW supports at most 8192 code units.
        if original.len() > 8192 || original.contains(&0) {
            DrawTextW(
                dc,
                original.as_ptr(),
                original.len() as i32,
                &mut label,
                LABEL_FLAGS,
            );
            return;
        }
        let mut cached = row.labels[column].borrow_mut();
        if let Some(layout) = cached.as_ref().filter(|layout| {
            layout.width == label.right - label.left
                && layout.font == self.font
                && layout.dpi == self.dpi
        }) {
            layout.paint(dc, label, original, self.text_height);
        } else {
            let matches = row.matches.get(column).map_or(&[][..], Vec::as_slice);
            let layout = self
                .advances
                .measure(label, original, matches, self.font, self.dpi, column == 2)
                .unwrap_or_else(|| {
                    CellTextLayout::measure(
                        dc,
                        label,
                        original,
                        matches,
                        self.font,
                        self.dpi,
                        column == 2,
                    )
                });
            layout.paint(dc, label, original, self.text_height);
            let bytes = layout.shortened.as_deref().map_or(0, std::mem::size_of_val)
                + std::mem::size_of_val(&*layout.highlights);
            *cached = (bytes <= 32 * 1024).then_some(layout);
        }
    }
    fn row_icon(&mut self, name: &str, dir: bool) -> RowIcon {
        let key = if dir {
            "<folder>".into()
        } else {
            Path::new(name)
                .extension()
                .map(|ext| format!(".{}", ext.to_string_lossy().to_lowercase()))
                .unwrap_or_else(|| "<file>".into())
        };
        // Shell providers and Office icon handlers can load DLLs or touch disk.
        // Never invoke them in owner-data callbacks or while painting a frame.
        if self.icons.len() < 2048
            && !self.icons.contains_key(&key)
            && !self.pending_icons.contains(&key)
            && self.icon_tx.try_send(key.clone()).is_ok()
        {
            self.pending_icons.insert(key.clone());
        }
        RowIcon::Shell(key)
    }
    unsafe fn sort_indicator(&self) {
        let header = SendMessageW(self.list, LVM_GETHEADER, 0, 0) as HWND;
        let sorted = search_chrome::sort_column(self.settings.sort);
        for i in 0..5 {
            let mut item = HDITEMW {
                mask: HDI_FORMAT,
                ..zeroed()
            };
            SendMessageW(header, HDM_GETITEMW, i, &mut item as *mut _ as isize);
            let previous = item.fmt;
            item.fmt &= !(HDF_SORTUP | HDF_SORTDOWN);
            if i == sorted {
                item.fmt |= if self.settings.descending {
                    HDF_SORTDOWN
                } else {
                    HDF_SORTUP
                };
            }
            if previous != item.fmt {
                SendMessageW(header, HDM_SETITEMW, i, &item as *const _ as isize);
            }
        }
    }
    unsafe fn selected(&self) -> Option<usize> {
        let focused = SendMessageW(
            self.list,
            LVM_GETNEXTITEM,
            usize::MAX,
            (LVNI_FOCUSED | LVNI_SELECTED) as isize,
        );
        if focused >= 0 {
            return Some(focused as usize);
        }
        let selected = SendMessageW(
            self.list,
            LVM_GETNEXTITEM,
            usize::MAX,
            LVNI_SELECTED as isize,
        );
        (selected >= 0).then_some(selected as usize)
    }
    unsafe fn selected_items(&self) -> Vec<usize> {
        let count = SendMessageW(self.list, LVM_GETSELECTEDCOUNT, 0, 0).max(0) as usize;
        let mut result = Vec::with_capacity(count);
        let mut item = usize::MAX;
        loop {
            let next = SendMessageW(self.list, LVM_GETNEXTITEM, item, LVNI_SELECTED as isize);
            if next < 0 {
                break;
            }
            item = next as usize;
            result.push(item);
        }
        result
    }
    unsafe fn selected_paths(&self) -> Result<Vec<String>, String> {
        self.selected_files(|_, path| path)
    }
    unsafe fn selected_files<T>(
        &self,
        file: impl Fn(usize, String) -> T,
    ) -> Result<Vec<T>, String> {
        if !self.rows_current() {
            return Err("목록 갱신이 끝난 뒤 다시 선택하세요.".into());
        }
        let count = SendMessageW(self.list, LVM_GETSELECTEDCOUNT, 0, 0);
        if count > 4096 {
            return Err("파일 작업은 한 번에 4,096개까지 가능합니다. 나누어 선택하세요.".into());
        }
        let mut paths = Vec::with_capacity(count.max(0) as usize);
        let mut bytes = 0;
        for item in self.selected_items() {
            let path = self
                .result_path(item)
                .ok_or("목록이 변경되었습니다. 다시 선택하세요.")?;
            bytes += path.len();
            if bytes > 2 * 1024 * 1024 {
                return Err("경로 합계가 2MiB를 초과했습니다. 나누어 선택하세요.".into());
            }
            paths.push(file(self.rows[item] as usize, path));
        }
        Ok(paths)
    }
    fn result_path(&self, item: usize) -> Option<String> {
        if !self.rows_current() {
            return None;
        }
        self.rows.get(item).and_then(|row| {
            self.engine.as_ref().and_then(|engine| {
                ((*row as usize) < engine.index().len())
                    .then(|| engine.index().full_path(*row as usize))
            })
        })
    }
    unsafe fn copy(&mut self, item: usize, force: bool) {
        if !force && crate::file_clipboard::has_files() {
            self.notice = "파일 클립보드 유지 · Ctrl+V: 붙여넣기 · Ctrl+Shift+C: 경로 복사".into();
            self.update_status();
            return;
        }
        let path = if self.list_frozen {
            self.frozen_copies
                .paths
                .get(&item)
                .map(|row| row.path.clone())
        } else {
            self.result_path(item)
        };
        if let Some(path) = path {
            self.notice = match platform::copy_path(&path) {
                Ok(()) => format!("경로 복사됨 · {path}"),
                Err(e) => e,
            };
            self.update_status();
        }
    }
    unsafe fn open(&mut self, item: usize, reveal: bool) {
        if let Some(path) = self.result_path(item) {
            let result = if reveal {
                platform::reveal_path(&path)
            } else {
                platform::open_path(&path)
            };
            if let Err(e) = result {
                self.notice = e;
                self.update_status();
            }
        }
    }
    unsafe fn open_parent(&mut self, item: usize) {
        let Some(path) = self.result_path(item) else {
            return;
        };
        let Some(parent) = Path::new(&path).parent() else {
            return;
        };
        let parent = parent.to_string_lossy().into_owned();
        let events = self.events.clone();
        std::thread::spawn(move || {
            if let Err(error) = platform::reveal_path(&parent) {
                events.send(AppEvent::Error(error));
            }
        });
    }
    unsafe fn prepare_drag_files(&self) -> Result<Vec<crate::file_clipboard::DragFile>, String> {
        if self.file_operation_in_progress
            || self.context_menu_active
            || self.rename_target.is_some()
            || self.searching
            || !self.rows_current()
        {
            return Err("파일 작업과 검색 결과 표시가 끝난 뒤 다시 선택해 주세요.".into());
        }
        let index = self.engine.as_ref().ok_or("검색 결과가 없습니다.")?.index();
        self.selected_files(|row, path| {
            let entry = index.entry(row);
            crate::file_clipboard::DragFile {
                path,
                is_dir: entry.is_dir,
                size: entry.size,
                created: entry.created,
                modified: entry.modified,
            }
        })
    }
    unsafe fn drag_files(&mut self) {
        // Background work does not invalidate the displayed snapshot. Capture
        // selected paths/metadata now; drag_active defers any publication while
        // the Shell's modal drag loop is running.
        let files = match self.prepare_drag_files() {
            Ok(files) if !files.is_empty() => files,
            Ok(_) => return,
            Err(error) => {
                self.notice = error;
                self.update_status();
                return;
            }
        };
        self.drag_active = true;
        self.file_operation_in_progress = true;
        ReleaseCapture();
        let result = crate::file_clipboard::drag_many(self.list as isize, &files);
        self.drag_active = false;
        self.file_operation_in_progress = false;
        self.notice = match result {
            Ok(true) => format!("파일 드롭 전달 완료 · {}개 항목", files.len()),
            Ok(false) => "파일 드래그를 취소했습니다.".into(),
            Err(error) => error,
        };
        // A target can move some files before cancelling or failing. Recheck
        // captured source paths even if the watcher stopped for an exit request.
        self.file_refresh_pending = true;
        for file in files {
            self.pending.enqueue(
                Event::new(EventKind::Remove(notify::event::RemoveKind::Any))
                    .add_path(PathBuf::from(file.path)),
                self.hwnd as isize,
            );
        }
        self.schedule_changes();
        self.update_status();
        self.finish_file_refresh();
        if !self.exit_after_file_operation
            && let Some(rebuild) = self.refresh_after_operation.take()
        {
            self.start_scan(false, rebuild);
        }
    }
    unsafe fn copy_file(&mut self, item: usize, cut: bool) {
        if self.file_operation_in_progress || self.searching || !self.rows_current() {
            self.notice = "파일 작업과 목록 갱신이 끝난 뒤 다시 선택해 주세요.".into();
            self.update_status();
            return;
        }
        let paths = match self.selected_paths() {
            Ok(paths) if !paths.is_empty() => paths,
            Ok(_) => return,
            Err(error) => {
                self.notice = error;
                self.update_status();
                return;
            }
        };
        let _ = item;
        self.notice = match crate::file_clipboard::copy_many(&paths, cut) {
            Ok(()) if cut => format!("잘라내기 준비 · {}개 항목", paths.len()),
            Ok(()) => format!("파일 복사됨 · {}개 항목", paths.len()),
            Err(error) => error,
        };
        self.update_status();
    }
    unsafe fn paste_files(&mut self, item: usize) {
        if SendMessageW(self.list, LVM_GETSELECTEDCOUNT, 0, 0) != 1 {
            self.notice = "붙여넣을 폴더나 그 폴더의 파일 하나를 선택하세요.".into();
            self.update_status();
            return;
        }
        if self.file_operation_in_progress
            || self.updating
            || self.searching
            || !self.rows_current()
        {
            self.notice = "파일 작업과 목록 갱신이 끝난 뒤 다시 선택해 주세요.".into();
            self.update_status();
            return;
        }
        let Some(path) = self.result_path(item) else {
            return;
        };
        // A folder row is the destination itself. For a file row use its
        // containing folder, matching the folder-path column.
        let destination = if Path::new(&path).is_dir() {
            PathBuf::from(&path)
        } else if let Some(parent) = Path::new(&path).parent() {
            parent.to_owned()
        } else {
            return;
        };
        let sequence = crate::file_clipboard::sequence();
        let owner = self.hwnd as isize;
        let events = self.events.clone();
        self.file_operation_in_progress = true;
        self.notice = format!("파일 붙여넣기 중 · {}", destination.display());
        self.update_status();
        if let Err(error) = std::thread::Builder::new()
            .name("file-paste".into())
            .spawn(move || {
                events.send(AppEvent::Pasted(crate::file_clipboard::paste(
                    owner,
                    destination,
                    sequence,
                )));
            })
        {
            self.file_operation_in_progress = false;
            self.notice = format!("붙여넣기를 시작할 수 없습니다: {error}");
            self.update_status();
        }
    }
    unsafe fn context_menu(&mut self) {
        if self.file_operation_in_progress {
            return;
        }
        let Some(item) = self.selected() else {
            return;
        };
        let Some(path) = self.result_path(item) else {
            return;
        };
        let mut point: POINT = zeroed();
        GetCursorPos(&mut point);
        let paths = match self.selected_paths() {
            Ok(paths) => paths,
            Err(error) => {
                self.notice = error;
                self.update_status();
                return;
            }
        };
        self.context_menu_active = true;
        let action = crate::shell_menu::show_many(self.hwnd as isize, &paths, point.x, point.y);
        self.context_menu_active = false;
        if !self.pending.is_empty() {
            self.schedule_changes();
        }
        match action {
            Ok(crate::shell_menu::MenuAction::OpenLocation) => {
                let events = self.events.clone();
                std::thread::spawn(move || {
                    if let Err(error) = platform::reveal_path(&path) {
                        events.send(AppEvent::Error(error));
                    }
                });
            }
            Ok(crate::shell_menu::MenuAction::CopyPath) => {
                self.notice = match platform::copy_path(&paths.join("\r\n")) {
                    Ok(()) => format!("경로 복사됨 · {}개 항목", paths.len()),
                    Err(error) => error,
                };
                self.update_status();
            }
            Ok(crate::shell_menu::MenuAction::Rename) => {
                if self.result_path(item).as_deref() == Some(&path) {
                    self.begin_rename(item);
                } else {
                    self.notice = "목록이 변경되었습니다. 파일을 다시 선택하세요.".into();
                    self.update_status();
                }
            }
            Ok(crate::shell_menu::MenuAction::CopyFiles) => self.copy_file(item, false),
            Ok(crate::shell_menu::MenuAction::CutFiles) => self.copy_file(item, true),
            Ok(crate::shell_menu::MenuAction::DeleteFiles) => self.delete_file(item),
            Err(error) => {
                self.notice = error;
                self.update_status();
            }
            _ => {}
        }
    }
    unsafe fn begin_rename(&mut self, item: usize) {
        if SendMessageW(self.list, LVM_GETSELECTEDCOUNT, 0, 0) > 1 {
            self.notice = "이름을 변경할 항목 하나를 선택하세요.".into();
            self.update_status();
            return;
        }
        if self.indexing || self.updating || self.file_operation_in_progress {
            return;
        }
        self.rename_target = self.result_path(item);
        if self.rename_target.is_none() {
            return;
        }
        SetFocus(self.list);
        let edit = SendMessageW(self.list, LVM_EDITLABELW, item, 0) as HWND;
        if edit.is_null() {
            self.rename_target = None;
        }
    }
    unsafe fn rename_file(&mut self, original: &str, name: &str) {
        if name.is_empty()
            || matches!(name, "." | "..")
            || name.ends_with([' ', '.'])
            || name
                .chars()
                .any(|ch| ch < ' ' || "\\/:*?\"<>|".contains(ch))
        {
            self.notice = "파일 이름에 사용할 수 없는 문자가 있습니다.".into();
            self.update_status();
            return;
        }
        let target = Path::new(original).with_file_name(name);
        if target == Path::new(original) {
            return;
        }
        let target_text = target.to_string_lossy().into_owned();
        // MoveFileW fails if a different file already has the requested name;
        // it never replaces that file, even if it appears during this call.
        if MoveFileW(wide(original).as_ptr(), wide(&target_text).as_ptr()) == 0 {
            self.notice = format!(
                "이름 변경 실패: {}",
                std::io::Error::from_raw_os_error(GetLastError() as i32)
            );
        } else {
            self.notice = format!("이름 변경됨 · {name}");
            let change = Event::new(EventKind::Modify(notify::event::ModifyKind::Name(
                notify::event::RenameMode::Both,
            )))
            .add_path(PathBuf::from(original))
            .add_path(target);
            self.pending.enqueue(change, self.hwnd as isize);
        }
        self.update_status();
    }
    unsafe fn delete_file(&mut self, item: usize) {
        if self.file_operation_in_progress || self.context_menu_active {
            return;
        }
        if self.indexing || self.updating || self.searching || !self.rows_current() {
            self.notice = "목록 갱신이 끝난 뒤 다시 선택해 주세요.".into();
            self.update_status();
            return;
        }
        // Capture the original path before entering a modal message loop. A
        // later search or index update must never change the deletion target.
        let paths = match self.selected_paths() {
            Ok(paths) if !paths.is_empty() => paths,
            Ok(_) => return,
            Err(error) => {
                self.notice = error;
                self.update_status();
                return;
            }
        };
        let _ = item;
        self.file_operation_in_progress = true;
        self.context_menu_active = true;
        let preview = paths
            .iter()
            .take(8)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("\n");
        let more = if paths.len() > 8 {
            format!("\n외 {}개 항목", paths.len() - 8)
        } else {
            String::new()
        };
        let message = format!(
            "선택한 {}개 항목을 삭제하시겠습니까?\n\n{preview}{more}\n\n폴더는 내부 항목도 함께 삭제됩니다.\n가능한 경우 휴지통으로 보냅니다. 영구 삭제가 필요하면 Windows에서 다시 확인합니다.",
            paths.len()
        );
        let answer = MessageBoxW(
            self.hwnd,
            wide(&message).as_ptr(),
            wide("Hyperfinder · 삭제 확인").as_ptr(),
            MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
        );
        self.context_menu_active = false;
        if !self.pending.is_empty() {
            self.schedule_changes();
        }
        if answer != IDYES || self.exit_after_file_operation {
            self.file_operation_in_progress = false;
            if self.exit_after_file_operation {
                self.request_exit();
            }
            return;
        }
        self.notice = format!("삭제 중 · {}개 항목", paths.len());
        self.update_status();
        let events = self.events.clone();
        let owner = self.hwnd as isize;
        if let Err(error) = std::thread::Builder::new()
            .name("file-delete".into())
            .spawn(move || {
                let result = platform::delete_paths(owner, &paths);
                events.send(AppEvent::Deleted { paths, result });
            })
        {
            self.file_operation_in_progress = false;
            self.notice = format!("삭제 작업을 시작할 수 없습니다: {error}");
            self.update_status();
        }
    }
    unsafe fn keyboard(&mut self, msg: &MSG) -> bool {
        if msg.message != WM_KEYDOWN {
            return false;
        }
        if self.rename_target.is_some() {
            return false;
        }
        let ctrl = GetKeyState(VK_CONTROL as i32) < 0;
        let first = msg.lParam & (1isize << 30) == 0;
        let plain = GetKeyState(VK_SHIFT as i32) >= 0 && GetKeyState(VK_MENU as i32) >= 0;
        match msg.wParam as u16 {
            VK_F1 => {
                if first {
                    self.show_help();
                }
                true
            }
            key if ctrl && plain && key == b'D' as u16 => {
                if first {
                    self.notice =
                        crate::bookmarks::add(&self.settings.query, self.search_options())
                            .unwrap_or_else(|e| e);
                    self.panel.refresh_bookmarks();
                    self.update_status();
                }
                true
            }
            key if ctrl && plain && key == b'B' as u16 => {
                if first {
                    self.show_bookmarks();
                }
                true
            }
            VK_SPACE if !ctrl && plain && GetFocus() == self.list => {
                if first {
                    self.show_preview();
                }
                true
            }
            VK_RETURN if ctrl && plain && GetFocus() == self.list => {
                if first
                    && let Some(item) = self.selected()
                    && let Some(path) = self.result_path(item)
                {
                    let events = self.events.clone();
                    std::thread::spawn(move || {
                        if let Err(err) = platform::reveal_path(&path) {
                            events.send(AppEvent::Error(err));
                        }
                    });
                }
                true
            }
            VK_ESCAPE => {
                if !self.panel.hwnd.is_null() {
                    self.panel.close();
                    return true;
                }
                self.hide();
                true
            }
            key if ctrl && (key == b'F' as u16 || key == b'L' as u16) => {
                SetFocus(self.query);
                SendMessageW(self.query, EM_SETSEL, 0, -1);
                true
            }
            key if ctrl && key == b'A' as u16 && GetFocus() == self.query => {
                SendMessageW(self.query, EM_SETSEL, 0, -1);
                true
            }
            key if ctrl && key == b'A' as u16 && GetFocus() == self.list => {
                if self.rows_current() {
                    let state = LVITEMW {
                        stateMask: LVIS_SELECTED,
                        state: LVIS_SELECTED,
                        ..zeroed()
                    };
                    SendMessageW(
                        self.list,
                        LVM_SETITEMSTATE,
                        usize::MAX,
                        &state as *const _ as isize,
                    );
                }
                true
            }
            key if ctrl && key == b'C' as u16 && GetFocus() == self.list => {
                if let Some(item) = self.selected() {
                    if GetKeyState(VK_SHIFT as i32) < 0 {
                        match self
                            .selected_paths()
                            .and_then(|paths| platform::copy_path(&paths.join("\r\n")))
                        {
                            Ok(()) => self.notice = "선택한 항목의 경로 복사됨".into(),
                            Err(error) => self.notice = error,
                        }
                        self.update_status();
                    } else if msg.lParam & (1isize << 30) == 0 {
                        self.copy_file(item, false);
                    }
                }
                true
            }
            key if ctrl && key == b'X' as u16 && GetFocus() == self.list => {
                if msg.lParam & (1isize << 30) == 0 {
                    if let Some(item) = self.selected() {
                        self.copy_file(item, true);
                    }
                }
                true
            }
            key if ctrl && key == b'V' as u16 && GetFocus() == self.list => {
                if msg.lParam & (1isize << 30) == 0 {
                    if let Some(item) = self.selected() {
                        self.paste_files(item);
                    } else {
                        self.notice = "붙여넣을 폴더나 그 폴더 안의 파일을 선택하세요.".into();
                        self.update_status();
                    }
                }
                true
            }
            VK_RETURN if GetFocus() == self.list => {
                if let Some(item) = self.selected() {
                    self.open(item, false);
                }
                true
            }
            VK_DOWN if GetFocus() == self.query && !self.rows.is_empty() && !self.list_frozen => {
                SetFocus(self.list);
                let state = LVITEMW {
                    stateMask: LVIS_SELECTED | LVIS_FOCUSED,
                    state: LVIS_SELECTED | LVIS_FOCUSED,
                    ..zeroed()
                };
                SendMessageW(self.list, LVM_SETITEMSTATE, 0, &state as *const _ as isize);
                true
            }
            VK_F5 if !self.indexing => {
                self.start_scan(false, GetKeyState(VK_SHIFT as i32) < 0);
                true
            }
            VK_F2 if GetFocus() == self.list => {
                if let Some(item) = self.selected() {
                    self.begin_rename(item);
                }
                true
            }
            VK_DELETE if GetFocus() == self.list => {
                // Only the first plain Delete press opens confirmation. Editing
                // text and holding the key must not cause repeated deletions.
                if !ctrl && GetKeyState(VK_SHIFT as i32) >= 0 && msg.lParam & (1isize << 30) == 0 {
                    if let Some(item) = self.selected() {
                        self.delete_file(item);
                    }
                }
                true
            }
            VK_APPS if GetFocus() == self.list => {
                self.context_menu();
                true
            }
            VK_F10 if GetFocus() == self.list && GetKeyState(VK_SHIFT as i32) < 0 => {
                self.context_menu();
                true
            }
            _ => false,
        }
    }
    unsafe fn handle_shell(&mut self) {
        while let Some(event) = self.shell.as_ref().and_then(|shell| shell.try_recv()) {
            match event {
                ShellEvent::Toggle => {
                    if IsWindowVisible(self.hwnd) != 0 && GetForegroundWindow() == self.hwnd {
                        self.hide();
                    } else {
                        self.show();
                    }
                }
                ShellEvent::Show => self.show(),
                ShellEvent::Exit => {
                    self.request_exit();
                }
            }
        }
    }
    unsafe fn request_exit(&mut self) {
        if self.file_operation_in_progress || self.file_refresh_pending {
            self.exit_after_file_operation = true;
            // The captured deletion path is explicitly refreshed on completion.
            // Stop unrelated incoming changes so a busy drive cannot postpone
            // an already requested exit indefinitely.
            self.watcher = None;
            self.notice = "파일 작업을 마친 뒤 종료합니다.".into();
            self.update_status();
            self.finish_file_refresh();
            return;
        }
        self.remember_geometry();
        DestroyWindow(self.hwnd);
    }
    unsafe fn show(&mut self) {
        KillTimer(self.hwnd, IDLE_TIMER);
        ShowWindow(
            self.hwnd,
            if IsIconic(self.hwnd) != 0 {
                SW_RESTORE
            } else {
                SW_SHOW
            },
        );
        SetForegroundWindow(self.hwnd);
        SetFocus(self.query);
        if self.resident_active {
            self.poll_resident();
            self.schedule_resident_poll();
        }
        if !self.pending.is_empty() {
            SetTimer(self.hwnd, CHANGE_TIMER, 1, None);
        }
    }
    unsafe fn hide(&mut self) {
        self.panel.close();
        SetTimer(self.hwnd, IDLE_TIMER, 120000, None);
        self.remember_geometry();
        let _ = self.settings.save();
        SetFocus(null_mut());
        ShowWindow(self.hwnd, SW_HIDE);
        self.schedule_changes();
    }
    unsafe fn schedule_changes(&self) {
        if self.pending.is_empty() {
            return;
        }
        // A visible result list is still in use beside Explorer or a drop target.
        // Windows can also decline SetForegroundWindow on a tray restore.
        // Reserve the long batch interval for hidden or minimized windows.
        let visible = IsWindowVisible(self.hwnd) != 0 && IsIconic(self.hwnd) == 0;
        let delay = self.pending.delay_ms(visible || self.file_refresh_pending);
        let delay = if self.pending.requires_full_scan(&self.settings.roots) {
            delay.max(self.pending.full_scan_delay_ms())
        } else {
            delay
        };
        SetTimer(self.hwnd, CHANGE_TIMER, delay, None);
    }
    unsafe fn defer_save(&self) {
        SetTimer(self.hwnd, SAVE_TIMER, 450, None);
    }
    unsafe fn remember_geometry(&mut self) {
        let mut placement: WINDOWPLACEMENT = zeroed();
        placement.length = size_of::<WINDOWPLACEMENT>() as u32;
        if GetWindowPlacement(self.hwnd, &mut placement) != 0 {
            self.settings.maximized = placement.showCmd == SW_SHOWMAXIMIZED as u32;
            let r = placement.rcNormalPosition;
            if r.right - r.left >= 600 && r.bottom - r.top >= 300 {
                self.settings.window_size = [(r.right - r.left) as f32, (r.bottom - r.top) as f32];
                self.settings.window_pos = Some([r.left as f32, r.top as f32]);
            }
        }
        self.settings.query = control_text(self.query);
    }
    unsafe fn remember_columns(&mut self) {
        for i in 0..5 {
            let width = SendMessageW(self.list, LVM_GETCOLUMNWIDTH, i, 0) as i32;
            if width > 0 {
                self.settings.column_widths[i] = width;
            }
        }
    }
    unsafe fn update_status(&self) {
        if self.list_frozen && self.notice.is_empty() {
            return;
        }
        let total = self
            .engine
            .as_ref()
            .map_or(self.display_total, |engine| engine.index().len());
        let text = if !self.notice.is_empty() {
            if self.notice.starts_with("정규식 오류") {
                format!("정규식 오류 · {}", search_chrome::regex_error(&self.notice))
            } else {
                self.notice.clone()
            }
        } else {
            format!(
                "{}{} / {}개  ·  {}  ·  {}{}  ·  {}",
                if self.rows.is_empty()
                    && !self.settings.query.is_empty()
                    && !self.searching
                    && self.engine.is_some()
                {
                    "검색 결과 없음 · "
                } else {
                    ""
                },
                search_chrome::count(self.rows.len()),
                search_chrome::count(total),
                if self.elapsed < 1.0 {
                    "<1 ms".into()
                } else {
                    format!("{:.0} ms", self.elapsed)
                },
                if !self.updating && !self.indexing && !self.pending.is_empty() {
                    "변경 대기 · 기존 목록 검색 가능"
                } else {
                    &self.index_message
                },
                if self.searching { " · 검색 중" } else { "" },
                if self
                    .shell
                    .as_ref()
                    .is_some_and(|shell| shell.hotkey_error.is_some())
                {
                    "단축키를 설정에서 확인하세요."
                } else {
                    &self.settings.hotkey
                }
            )
        };
        let selected = SendMessageW(self.list, LVM_GETSELECTEDCOUNT, 0, 0);
        let text = if selected > 1 {
            format!("{text} · {selected}개 선택")
        } else {
            text
        };
        if *self.status_text.borrow() != text {
            let error_changed = search_chrome::input_error(&self.status_text.borrow())
                != search_chrome::input_error(&text);
            let accessible = wide(&text);
            *self.status_text.borrow_mut() = text;
            // Store the accessible caption immediately but let WM_PAINT
            // coalesce redraws. The static's WM_SETTEXT draws synchronously.
            DefWindowProcW(self.status, WM_SETTEXT, 0, accessible.as_ptr() as isize);
            InvalidateRect(self.status, null(), 0);
            if error_changed {
                InvalidateRect(self.query_frame, null(), 0);
            }
        }
    }
    unsafe fn draw_button(&self, l: LPARAM) {
        let draw = &*(l as *const DRAWITEMSTRUCT);
        if draw.CtlType == ODT_COMBOBOX {
            let selected =
                draw.itemState & ODS_SELECTED != 0 && draw.itemState & ODS_COMBOBOXEDIT == 0;
            let brush = CreateSolidBrush(if selected { 0x00694a36 } else { INPUT_BG });
            FillRect(draw.hDC, &draw.rcItem, brush);
            DeleteObject(brush);
            SetTextColor(draw.hDC, FG);
            SetBkMode(draw.hDC, TRANSPARENT as i32);
            SelectObject(draw.hDC, self.font);
            let label = match draw.itemID {
                0 => "파일 + 폴더",
                1 => "파일",
                2 => "폴더",
                _ => "",
            };
            let text = wide(label);
            let mut rect = draw.rcItem;
            rect.left += 5;
            rect.right -= 3;
            DrawTextW(
                draw.hDC,
                text.as_ptr(),
                -1,
                &mut rect,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );
            if draw.itemState & ODS_FOCUS != 0 {
                let mut rect = draw.rcItem;
                InflateRect(&mut rect, -2, -2);
                DrawFocusRect(draw.hDC, &rect);
            }
            return;
        }
        let active = draw.itemState & ODS_SELECTED != 0;
        let disabled = draw.itemState & ODS_DISABLED != 0;
        let hot = draw.itemState & ODS_HOTLIGHT != 0;
        let surface = if active {
            SELECTION
        } else if hot {
            HOVER
        } else {
            0x00382e28
        };
        search_chrome::rounded(
            draw.hDC,
            draw.rcItem,
            surface,
            if hot { ACCENT } else { EDGE },
            self.px(10),
        );
        SetTextColor(draw.hDC, if disabled { MUTED } else { FG });
        SetBkMode(draw.hDC, TRANSPARENT as i32);
        let control_font = SendMessageW(draw.hwndItem, WM_GETFONT, 0, 0) as HFONT;
        SelectObject(
            draw.hDC,
            if control_font.is_null() {
                self.font
            } else {
                control_font
            },
        );
        let mut rect = draw.rcItem;
        let text = if draw.CtlID == INDEX_MENU as u32 {
            let padding = (10 * self.dpi / 96) as i32;
            search_chrome::chevron(
                draw.hDC,
                rect.right - padding,
                (rect.top + rect.bottom) / 2,
                (4 * self.dpi / 96) as i32,
                true,
                MUTED,
            );
            rect.right -= padding + padding / 2;
            wide("인덱스")
        } else {
            wide(&control_text(draw.hwndItem))
        };
        DrawTextW(
            draw.hDC,
            text.as_ptr(),
            -1,
            &mut rect,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
        if draw.itemState & ODS_FOCUS != 0 {
            let mut focus = draw.rcItem;
            InflateRect(&mut focus, -3, -3);
            DrawFocusRect(draw.hDC, &focus);
        }
    }
    unsafe fn release_error(&mut self, error: &str) {
        self.notice = error.into();
        if !self.settings_window.is_null() {
            SetWindowTextW(self.settings_error, wide(error).as_ptr());
        }
        self.update_status();
    }
    unsafe fn refresh_release_controls(&self) {
        if self.settings_window.is_null() {
            return;
        }
        SetWindowTextW(
            GetDlgItem(self.settings_window, RELEASE_STATUS as i32),
            wide(&self.release_text).as_ptr(),
        );
        let button = GetDlgItem(self.settings_window, CHECK_RELEASE as i32);
        SetWindowTextW(
            button,
            wide(if self.release_busy {
                "처리 중…"
            } else if self.staged_release.is_some() {
                "설치 후 재실행"
            } else if self.available_release.is_some() {
                "업데이트 설치…"
            } else {
                "업데이트 확인"
            })
            .as_ptr(),
        );
        EnableWindow(button, (!self.release_busy) as i32);
    }
    unsafe fn check_release(&mut self, manual: bool) {
        if self.release_busy {
            return;
        }
        if self.staged_release.is_some() {
            self.install_release();
            return;
        }
        if self.available_release.is_some() {
            self.download_release();
            return;
        }
        self.release_busy = true;
        self.release_text = format!("현재 v{} · 확인 중…", updater::VERSION);
        self.refresh_release_controls();
        let events = self.events.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("release-check".into())
            .spawn(move || {
                events.send(AppEvent::ReleaseChecked {
                    manual,
                    result: updater::check(),
                });
            })
        {
            self.release_busy = false;
            self.release_error(&error.to_string());
            self.refresh_release_controls();
        }
    }
    unsafe fn download_release(&mut self) {
        let Some(release) = self.available_release.clone() else {
            return;
        };
        if self.release_busy {
            return;
        }
        let owner = if self.settings_window.is_null() {
            self.hwnd
        } else {
            self.settings_window
        };
        let answer = MessageBoxW(owner, wide(&format!("현재 v{} → 새 버전 v{}\n\n앱과 등록된 백그라운드 인덱서를 함께 업데이트할까요?\n인덱서 교체 시 관리자 승인이 필요합니다. 앱을 다시 실행합니다.\n저장된 설정과 인덱스는 유지됩니다. 저장하지 않은 설정은 적용되지 않습니다.", updater::VERSION, release.version)).as_ptr(), wide("Hyperfinder 업데이트").as_ptr(), MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2);
        if answer != IDYES {
            return;
        }
        self.release_busy = true;
        self.release_text = format!("v{} 다운로드 중…", release.version);
        self.refresh_release_controls();
        let events = self.events.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("release-download".into())
            .spawn(move || {
                events.send(AppEvent::ReleaseDownloaded(updater::download(&release)));
            })
        {
            self.release_busy = false;
            self.release_error(&error.to_string());
            self.refresh_release_controls();
        }
    }
    unsafe fn install_release(&mut self) {
        if self.file_operation_in_progress
            || self.file_refresh_pending
            || self.drag_active
            || self.context_menu_active
            || self.rename_target.is_some()
            || self.indexing
        {
            self.release_error("다운로드가 완료되었습니다. 진행 중인 파일 작업·인덱싱을 마친 뒤 ‘설치 후 재실행’을 누르세요.");
            return;
        }
        self.remember_geometry();
        if let Err(error) = self.settings.save() {
            self.release_error(&error);
            return;
        }
        if let Some(staged) = self.staged_release.take() {
            match staged.launch() {
                Ok(()) => self.request_exit(),
                Err(error) => {
                    self.release_text = "설치 실패 · 다시 시도하세요".into();
                    self.release_error(&error);
                }
            }
        }
    }
    unsafe fn show_settings(&mut self) {
        if !self.settings_window.is_null() {
            SetForegroundWindow(self.settings_window);
            return;
        }
        let mut rect: RECT = zeroed();
        GetWindowRect(self.hwnd, &mut rect);
        let scale = self.dpi as f32 / 96.0;
        let mut width = (580.0 * scale) as i32;
        let mut height = (720.0 * scale) as i32;
        let mut x = rect.left + 70;
        let mut y = rect.top + 70;
        let mut monitor: MONITORINFO = zeroed();
        monitor.cbSize = size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(
            MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST),
            &mut monitor,
        ) != 0
        {
            let work = monitor.rcWork;
            width = width.min(work.right - work.left);
            height = height.min(work.bottom - work.top);
            x = x.clamp(work.left, work.right - width);
            y = y.clamp(work.top, work.bottom - height);
        }
        self.settings_window = CreateWindowExW(
            WS_EX_DLGMODALFRAME | WS_EX_CONTROLPARENT,
            wide(SETTINGS_CLASS).as_ptr(),
            wide("Hyperfinder 설정").as_ptr(),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            x,
            y,
            width,
            height,
            self.hwnd,
            null_mut(),
            GetModuleHandleW(null()),
            self as *mut App as _,
        );
        self.refresh_release_controls();
        self.refresh_indexer_button();
        SetFocus(GetDlgItem(self.settings_window, SAVE_SETTINGS as i32));
    }
    unsafe fn settings_controls(&mut self, hwnd: HWND) {
        let scale = GetDpiForWindow(hwnd).max(96) as f32 / 96.0;
        let mut client: RECT = zeroed();
        GetClientRect(hwnd, &mut client);
        let available = ((client.bottom - client.top) as f32 / scale) as i32;
        let list_height = (110 - ((680 - available).max(0) + 1) / 2).max(54);
        let shift = 110 - list_height;
        let s = |v: i32| (v as f32 * scale).round() as i32;
        let place = |child, x, y, width, height| {
            MoveWindow(child, s(x), s(y), s(width), s(height), 1);
        };
        Self::dark_title(hwnd);
        let label = self.control("Static", "전역 단축키", 0, 210, hwnd);
        place(label, 16, 14, 530, 24);
        self.hotkey_edit = self.control(
            "Edit",
            &self.settings.hotkey,
            WS_TABSTOP | WS_BORDER | ES_AUTOHSCROLL as u32 | ES_READONLY as u32,
            HOTKEY_EDIT,
            hwnd,
        );
        place(self.hotkey_edit, 16, 42, 530, 28);
        SetWindowSubclass(
            self.hotkey_edit,
            Some(hotkey_subclass),
            HOTKEY_EDIT,
            self as *mut Self as usize,
        );
        let label = self.control(
            "Static",
            "칸을 클릭한 뒤 Ctrl / Alt / Shift / Win과 키를 함께 누르세요.",
            0,
            214,
            hwnd,
        );
        place(label, 16, 75, 530, 24);
        let label = self.control("Static", "검색 폴더", 0, 211, hwnd);
        place(label, 16, 108, 530, 24);
        self.roots_edit = self.control(
            "ListBox",
            "",
            WS_TABSTOP
                | WS_BORDER
                | WS_VSCROLL
                | WS_HSCROLL
                | LBS_EXTENDEDSEL as u32
                | LBS_NOINTEGRALHEIGHT as u32,
            ROOTS_EDIT,
            hwnd,
        );
        place(self.roots_edit, 16, 136, 430, list_height);
        for root in &self.settings.roots {
            SendMessageW(
                self.roots_edit,
                LB_ADDSTRING,
                0,
                wide(&root.to_string_lossy()).as_ptr() as isize,
            );
        }
        let add = self.control(
            "Button",
            "추가…",
            WS_TABSTOP | BS_OWNERDRAW as u32,
            ADD_ROOT,
            hwnd,
        );
        let remove = self.control(
            "Button",
            "삭제",
            WS_TABSTOP | BS_OWNERDRAW as u32,
            REMOVE_ROOT,
            hwnd,
        );
        place(add, 458, 136, 88, 30);
        place(remove, 458, 174, 88, 30);
        self.folder_extent(self.roots_edit);
        let label = self.control("Static", "제외 폴더 (하위 항목 포함)", 0, 223, hwnd);
        place(label, 16, 260 - shift, 530, 24);
        self.excluded_edit = self.control(
            "ListBox",
            "",
            WS_TABSTOP
                | WS_BORDER
                | WS_VSCROLL
                | WS_HSCROLL
                | LBS_EXTENDEDSEL as u32
                | LBS_NOINTEGRALHEIGHT as u32,
            EXCLUDED_EDIT,
            hwnd,
        );
        place(self.excluded_edit, 16, 288 - shift, 430, list_height);
        for folder in &self.settings.excluded_folders {
            SendMessageW(
                self.excluded_edit,
                LB_ADDSTRING,
                0,
                wide(&folder.to_string_lossy()).as_ptr() as isize,
            );
        }
        let add = self.control(
            "Button",
            "추가…",
            WS_TABSTOP | BS_OWNERDRAW as u32,
            ADD_EXCLUDED,
            hwnd,
        );
        let remove = self.control(
            "Button",
            "해제",
            WS_TABSTOP | BS_OWNERDRAW as u32,
            REMOVE_EXCLUDED,
            hwnd,
        );
        place(add, 458, 288 - shift, 88, 30);
        place(remove, 458, 326 - shift, 88, 30);
        self.folder_extent(self.excluded_edit);
        let label = self.control("Static", "글자 크기 (8~20pt)", 0, 212, hwnd);
        place(label, 16, 420 - shift * 2, 240, 28);
        self.font_edit = self.control(
            "Edit",
            &format!("{}", self.settings.font_size),
            WS_TABSTOP | WS_BORDER | ES_AUTOHSCROLL as u32,
            FONT_EDIT,
            hwnd,
        );
        place(self.font_edit, 270, 418 - shift * 2, 90, 28);
        self.auto_fast = self.control(
            "Button",
            "시작 시 고속 동기화 · 관리자 권한 확인",
            WS_TABSTOP | BS_AUTOCHECKBOX as u32,
            AUTO_FAST,
            hwnd,
        );
        SetWindowTheme(self.auto_fast, wide("").as_ptr(), wide("").as_ptr());
        SendMessageW(
            self.auto_fast,
            BM_SETCHECK,
            self.settings.fast_index as usize,
            0,
        );
        place(self.auto_fast, 16, 458 - shift * 2, 330, 28);
        let install_indexer = self.control(
            "Button",
            "백그라운드 인덱서 등록",
            WS_TABSTOP | BS_OWNERDRAW as u32,
            INSTALL_INDEXER,
            hwnd,
        );
        place(install_indexer, 350, 456 - shift * 2, 196, 30);
        self.settings_error = self.control(
            "Static",
            "제외 폴더와 하위 항목은 검색하지 않습니다. 목록을 변경해도 실제 폴더는 삭제하지 않습니다.",
            0,
            213,
            hwnd,
        );
        place(self.settings_error, 16, 496 - shift * 2, 530, 48);
        self.auto_release = self.control(
            "Button",
            "시작할 때 새 버전 확인",
            WS_TABSTOP | BS_AUTOCHECKBOX as u32,
            AUTO_RELEASE,
            hwnd,
        );
        SetWindowTheme(self.auto_release, wide("").as_ptr(), wide("").as_ptr());
        SendMessageW(
            self.auto_release,
            BM_SETCHECK,
            self.settings.check_updates_on_startup as usize,
            0,
        );
        place(self.auto_release, 16, 548 - shift * 2, 530, 28);
        let version = self.control("Static", &self.release_text, 0, RELEASE_STATUS, hwnd);
        place(version, 16, 586 - shift * 2, 305, 28);
        let check = self.control(
            "Button",
            "업데이트 확인",
            WS_TABSTOP | BS_OWNERDRAW as u32,
            CHECK_RELEASE,
            hwnd,
        );
        place(check, 330, 582 - shift * 2, 216, 32);
        // WM_CREATE runs before settings_window receives CreateWindowEx's return.
        EnableWindow(check, (!self.release_busy) as i32);
        let save = self.control(
            "Button",
            "저장",
            WS_TABSTOP | BS_OWNERDRAW as u32,
            SAVE_SETTINGS,
            hwnd,
        );
        place(save, 446, 630 - shift * 2, 100, 30);
    }
    unsafe fn folder_paths(&self, list: HWND) -> Vec<PathBuf> {
        let count = SendMessageW(list, LB_GETCOUNT, 0, 0).max(0) as usize;
        (0..count)
            .filter_map(|i| {
                let length = SendMessageW(list, LB_GETTEXTLEN, i, 0);
                if !(0..=32768).contains(&length) {
                    return None;
                }
                let mut buffer = vec![0u16; length as usize + 1];
                SendMessageW(list, LB_GETTEXT, i, buffer.as_mut_ptr() as isize);
                Some(PathBuf::from(String::from_utf16_lossy(
                    &buffer[..length as usize],
                )))
            })
            .collect()
    }
    unsafe fn folder_extent(&self, list: HWND) {
        let dc = GetDC(list);
        let old = SelectObject(dc, self.font);
        let width = self
            .folder_paths(list)
            .iter()
            .map(|p| {
                let text = wide(&p.to_string_lossy());
                let mut size: SIZE = zeroed();
                GetTextExtentPoint32W(dc, text.as_ptr(), text.len() as i32 - 1, &mut size);
                size.cx + 24
            })
            .max()
            .unwrap_or(0);
        SendMessageW(list, LB_SETHORIZONTALEXTENT, width as usize, 0);
        SelectObject(dc, old);
        ReleaseDC(list, dc);
    }
    unsafe fn add_folders(&mut self, list: HWND) {
        match platform::choose_folders(self.settings_window as isize) {
            Ok(paths) => {
                let mut existing = self.folder_paths(list);
                for path in paths {
                    if !existing
                        .iter()
                        .any(|old| normalized(old) == normalized(&path))
                    {
                        SendMessageW(
                            list,
                            LB_ADDSTRING,
                            0,
                            wide(&path.to_string_lossy()).as_ptr() as isize,
                        );
                        existing.push(path);
                    }
                }
                self.folder_extent(list);
            }
            Err(error) => {
                SetWindowTextW(self.settings_error, wide(&error).as_ptr());
            }
        }
    }
    unsafe fn remove_folders(&mut self, list: HWND) {
        let count = SendMessageW(list, LB_GETSELCOUNT, 0, 0).max(0) as usize;
        let mut items = vec![0i32; count];
        SendMessageW(list, LB_GETSELITEMS, count, items.as_mut_ptr() as isize);
        for &item in items.iter().rev() {
            SendMessageW(list, LB_DELETESTRING, item as usize, 0);
        }
        self.folder_extent(list);
    }
    unsafe fn resume_hotkey(&mut self) {
        if self.hotkey_paused {
            self.hotkey_paused = false;
            if let Some(shell) = &mut self.shell {
                if let Err(error) = shell.set_hotkey(&self.settings.hotkey) {
                    self.notice = error.clone();
                    if !self.settings_window.is_null() {
                        SetWindowTextW(self.settings_error, wide(&error).as_ptr());
                    }
                }
            }
        }
    }
    unsafe fn apply_settings(&mut self) {
        let hotkey = control_text(self.hotkey_edit).trim().to_owned();
        let mut roots: Vec<PathBuf> = Vec::new();
        for path in self.folder_paths(self.roots_edit) {
            if !path.is_absolute() || !path.is_dir() {
                SetWindowTextW(
                    self.settings_error,
                    wide(&format!("폴더를 확인하세요: {}", path.display())).as_ptr(),
                );
                return;
            }
            if !roots.iter().any(|old| normalized(old) == normalized(&path)) {
                roots.push(path);
            }
        }
        if roots.is_empty() {
            SetWindowTextW(
                self.settings_error,
                wide("검색할 폴더를 하나 이상 추가하세요.").as_ptr(),
            );
            return;
        }
        let excluded_folders = self.folder_paths(self.excluded_edit);
        if excluded_folders.len() > 256 || excluded_folders.iter().any(|path| !path.is_absolute()) {
            SetWindowTextW(
                self.settings_error,
                wide("제외 폴더는 절대 경로로 최대 256개까지 설정할 수 있습니다.").as_ptr(),
            );
            return;
        }
        let scope_changed = roots != self.settings.roots
            || crate::exclusions::FolderExclusions::new(&excluded_folders).paths()
                != crate::exclusions::FolderExclusions::new(&self.settings.excluded_folders)
                    .paths();
        if (self.indexing || self.updating) && scope_changed {
            SetWindowTextW(
                self.settings_error,
                wide("목록 갱신이 끝난 후 검색 폴더나 제외 폴더를 변경하세요.").as_ptr(),
            );
            return;
        }
        let font = match control_text(self.font_edit).parse::<f32>() {
            Ok(v) if (8.0..=20.0).contains(&v) => v,
            _ => {
                SetWindowTextW(
                    self.settings_error,
                    wide("글자 크기는 8~20 사이 숫자입니다.").as_ptr(),
                );
                return;
            }
        };
        if let Some(shell) = &mut self.shell {
            if let Err(error) = shell.set_hotkey(&hotkey) {
                SetWindowTextW(self.settings_error, wide(&error).as_ptr());
                return;
            }
        } else {
            match Shell::new_native(self.hwnd as isize, SHELL_EVENT, &hotkey) {
                Ok(shell) => self.shell = Some(shell),
                Err(error) => {
                    SetWindowTextW(self.settings_error, wide(&error).as_ptr());
                    return;
                }
            }
        }
        self.settings.roots = roots;
        self.settings.excluded_folders = excluded_folders;
        self.settings.hotkey = hotkey;
        self.settings.font_size = font;
        self.settings.fast_index = SendMessageW(self.auto_fast, BM_GETCHECK, 0, 0) != 0;
        self.settings.check_updates_on_startup =
            SendMessageW(self.auto_release, BM_GETCHECK, 0, 0) != 0;
        self.remember_geometry();
        if let Err(error) = self.settings.save() {
            SetWindowTextW(self.settings_error, wide(&error).as_ptr());
            return;
        }
        DestroyWindow(self.settings_window);
        self.install_font();
        self.layout();
        if scope_changed {
            self.pending = WatchInbox::default();
            self.configure_watcher();
            self.start_scan(true, false);
        }
        self.update_status();
    }
}

// The header keeps its native resize/click behavior. Its text is drawn here
// because Windows' dark header theme still inherits a black caption color.
unsafe extern "system" fn hotkey_subclass(
    hwnd: HWND,
    message: u32,
    w: WPARAM,
    l: LPARAM,
    id: usize,
    data: usize,
) -> LRESULT {
    let app = &mut *(data as *mut App);
    match message {
        WM_GETDLGCODE => return (DLGC_WANTALLKEYS | DLGC_WANTCHARS) as isize,
        WM_SETFOCUS => {
            if let Some(shell) = &app.shell {
                match shell.pause_hotkey() {
                    Ok(()) => app.hotkey_paused = true,
                    Err(error) => {
                        SetWindowTextW(app.settings_error, wide(&error).as_ptr());
                    }
                }
            }
            SendMessageW(hwnd, EM_SETSEL, 0, -1);
        }
        WM_KILLFOCUS => app.resume_hotkey(),
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            if w == VK_TAB as usize {
                SetFocus(GetNextDlgTabItem(
                    app.settings_window,
                    hwnd,
                    (GetKeyState(VK_SHIFT as i32) < 0) as i32,
                ));
            } else if w == VK_ESCAPE as usize {
                SetWindowTextW(hwnd, wide(&app.settings.hotkey).as_ptr());
                SetFocus(GetDlgItem(app.settings_window, SAVE_SETTINGS as i32));
            } else if let Some(text) = platform::captured_hotkey(
                w as u32,
                GetKeyState(VK_CONTROL as i32) < 0,
                GetKeyState(VK_MENU as i32) < 0,
                GetKeyState(VK_SHIFT as i32) < 0,
                GetKeyState(VK_LWIN as i32) < 0 || GetKeyState(VK_RWIN as i32) < 0,
            ) {
                SetWindowTextW(hwnd, wide(&text).as_ptr());
                SendMessageW(hwnd, EM_SETSEL, 0, -1);
                SetWindowTextW(
                    app.settings_error,
                    wide("입력한 단축키는 저장하면 적용됩니다.").as_ptr(),
                );
            }
            return 0;
        }
        WM_CHAR | WM_SYSCHAR => return 0,
        WM_NCDESTROY => {
            app.resume_hotkey();
            RemoveWindowSubclass(hwnd, Some(hotkey_subclass), id);
        }
        _ => {}
    }
    DefSubclassProc(hwnd, message, w, l)
}

unsafe extern "system" fn query_subclass(
    hwnd: HWND,
    message: u32,
    w: WPARAM,
    l: LPARAM,
    id: usize,
    select_on_click: usize,
) -> LRESULT {
    if message == WM_NCDESTROY {
        RemoveWindowSubclass(hwnd, Some(query_subclass), id);
        return DefSubclassProc(hwnd, message, w, l);
    }
    if message == WM_LBUTTONDOWN {
        // Only a click that acquires focus selects all. A second click places
        // the caret and dragging across the query keeps the native selection.
        SetWindowSubclass(
            hwnd,
            Some(query_subclass),
            id,
            (GetFocus() != hwnd) as usize,
        );
    }
    let result = DefSubclassProc(hwnd, message, w, l);
    if message == WM_SETFOCUS {
        SendMessageW(hwnd, EM_SETSEL, 0, -1);
    } else if message == WM_LBUTTONUP && select_on_click != 0 {
        let (mut start, mut end) = (0u32, 0u32);
        SendMessageW(
            hwnd,
            EM_GETSEL,
            &mut start as *mut u32 as usize,
            &mut end as *mut u32 as isize,
        );
        if start == end {
            SendMessageW(hwnd, EM_SETSEL, 0, -1);
        }
    }
    result
}

unsafe extern "system" fn list_subclass(
    hwnd: HWND,
    message: u32,
    w: WPARAM,
    l: LPARAM,
    id: usize,
    data: usize,
) -> LRESULT {
    if message == WM_NCDESTROY {
        let app = &*(data as *const App);
        if let Some(accessibility) = &app.accessibility {
            accessibility.disconnect();
        }
        RemoveWindowSubclass(hwnd, Some(list_subclass), id);
        return DefSubclassProc(hwnd, message, w, l);
    }
    // Column widths are constant for a single synchronous list paint.
    // Restore the previous scope for nested print/paint messages.
    if matches!(message, WM_PAINT | WM_PRINTCLIENT) {
        let app = data as *mut App;
        let prior = (*app).paint_columns;
        (*app).paint_columns = Some((*app).column_geometry());
        // A plain first-page replacement already has its own buffered surface.
        // Consume only a body-only update. Header, scrolling, focus, selection,
        // drag and print requests stay with the native virtual list.
        if message == WM_PAINT
            && w == 0
            && std::mem::take(&mut (*app).pending_body_paint)
            && !(*app).list_frozen
            && !(*app).rows.is_empty()
            && !(*app).drag_active
        {
            let mut dirty = RECT::default();
            if GetUpdateRect(hwnd, &mut dirty, 0) != 0 && dirty.top >= (*app).header_height() {
                let mut paint = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut paint);
                let ok = !dc.is_null() && (*app).paint_first_page(dc);
                EndPaint(hwnd, &paint);
                if ok {
                    (*app).paint_columns = prior;
                    return 0;
                }
                // Geometry or selection may have changed since invalidation.
                InvalidateRect(hwnd, &dirty, 0);
            }
        }
        let result = DefSubclassProc(hwnd, message, w, l);
        (*app).paint_columns = prior;
        return result;
    }
    let app = &*(data as *const App);
    if message == WM_GETOBJECT {
        if let Some(result) = app.accessibility.as_ref().and_then(|a| a.get_object(w, l)) {
            return result;
        }
    }
    if message == crate::accessibility::SNAPSHOT && l != 0 {
        let output = &mut *(l as *mut Option<crate::accessibility::View>);
        if let Some(engine) = &app.engine {
            let top = SendMessageW(hwnd, LVM_GETTOPINDEX, 0, 0).max(0) as usize;
            let mut rect: RECT = zeroed();
            GetWindowRect(hwnd, &mut rect);
            let mut row: RECT = zeroed();
            row.left = LVIR_BOUNDS as i32;
            let valid = SendMessageW(hwnd, LVM_GETITEMRECT, top, &mut row as *mut _ as isize) != 0;
            let mut origin = POINT { x: 0, y: 0 };
            ClientToScreen(hwnd, &mut origin);
            let focused = SendMessageW(hwnd, LVM_GETNEXTITEM, usize::MAX, LVNI_FOCUSED as isize);
            let mut horizontal: SCROLLINFO = zeroed();
            horizontal.cbSize = size_of::<SCROLLINFO>() as u32;
            horizontal.fMask = SIF_POS | SIF_RANGE | SIF_PAGE;
            GetScrollInfo(hwnd, SB_HORZ, &mut horizontal);
            *output = Some(crate::accessibility::View {
                engine: engine.clone(),
                rows: app.rows.clone(),
                epoch: app.accessibility_epoch,
                top,
                visible: (SendMessageW(hwnd, LVM_GETCOUNTPERPAGE, 0, 0).max(1) as usize + 1)
                    .min(256),
                rect,
                row_height: if valid {
                    (row.bottom - row.top).max(1)
                } else {
                    22
                },
                first_row_y: origin.y + if valid { row.top } else { 24 },
                focused: usize::try_from(focused).ok(),
                has_focus: GetFocus() == hwnd,
                horizontal: (
                    horizontal.nPos,
                    horizontal.nMax - horizontal.nMin + 1,
                    horizontal.nPage,
                ),
            });
        }
        return 1;
    }
    if message == crate::accessibility::ACTION && l != 0 {
        if app.rows_current() && !app.list_frozen {
            crate::accessibility::perform(
                hwnd,
                &mut *(l as *mut crate::accessibility::Action),
                app.accessibility_epoch,
                app.rows.len(),
            );
        }
        return 1;
    }
    if message == crate::accessibility::SELECTION && l != 0 {
        let selection = &mut *(l as *mut crate::accessibility::Selection);
        // Large selections are announced as invalidated; do not instantiate
        // millions of automation objects merely to read the selection property.
        if selection.epoch == app.accessibility_epoch
            && SendMessageW(hwnd, LVM_GETSELECTEDCOUNT, 0, 0) <= 4096
        {
            selection.rows = app.selected_items();
            selection.valid = true;
        }
        return 1;
    }
    if app.list_frozen
        && (matches!(
            message,
            WM_VSCROLL | WM_HSCROLL | WM_MOUSEWHEEL | WM_MOUSEHWHEEL | WM_CHAR | WM_UNICHAR
        ) || (message == WM_KEYDOWN
            && matches!(
                w as u16,
                VK_UP | VK_DOWN | VK_LEFT | VK_RIGHT | VK_HOME | VK_END | VK_PRIOR | VK_NEXT
            )))
    {
        return 0;
    }
    if message == WM_NOTIFY && l != 0 {
        let notice = &*(l as *const NMHDR);
        if notice.hwndFrom == SendMessageW(hwnd, LVM_GETHEADER, 0, 0) as HWND {
            let app = &*(data as *const App);
            if matches!(notice.code, HDN_ENDTRACKW | HDN_DIVIDERDBLCLICKW) {
                PostMessageW(app.hwnd, HEADER_CHANGED, 0, 0);
            }
            if notice.code == NM_CUSTOMDRAW {
                return app.draw_header(&*(l as *const NMCUSTOMDRAW));
            }
        }
    }
    let result = DefSubclassProc(hwnd, message, w, l);
    if matches!(
        message,
        WM_VSCROLL
            | WM_HSCROLL
            | WM_MOUSEWHEEL
            | WM_MOUSEHWHEEL
            | WM_KEYUP
            | WM_SETFOCUS
            | LVM_SCROLL
            | LVM_ENSUREVISIBLE
    ) {
        PostMessageW(app.hwnd, ACCESSIBILITY_CHANGED, 0, 0);
    }
    result
}

unsafe extern "system" fn combo_subclass(
    hwnd: HWND,
    message: u32,
    w: WPARAM,
    l: LPARAM,
    id: usize,
    data: usize,
) -> LRESULT {
    if message == WM_NCDESTROY {
        RemoveWindowSubclass(hwnd, Some(combo_subclass), id);
        return DefSubclassProc(hwnd, message, w, l);
    }
    let result = DefSubclassProc(hwnd, message, w, l);
    if matches!(message, WM_PAINT | WM_PRINTCLIENT) {
        let app = &*(data as *const App);
        let hdc = if message == WM_PRINTCLIENT {
            w as HDC
        } else {
            GetDC(hwnd)
        };
        if !hdc.is_null() {
            let mut info: COMBOBOXINFO = zeroed();
            info.cbSize = size_of::<COMBOBOXINFO>() as u32;
            if GetComboBoxInfo(hwnd, &mut info) != 0 {
                FillRect(hdc, &info.rcButton, app.input_background);
                let button = info.rcButton;
                search_chrome::chevron(
                    hdc,
                    (button.left + button.right) / 2,
                    (button.top + button.bottom) / 2,
                    (4 * app.dpi / 96) as i32,
                    true,
                    MUTED,
                );
                let mut bounds: RECT = zeroed();
                GetClientRect(hwnd, &mut bounds);
                let edge = CreateSolidBrush(if GetFocus() == hwnd { ACCENT } else { EDGE });
                FrameRect(hdc, &bounds, edge);
                DeleteObject(edge);
            }
            if message != WM_PRINTCLIENT {
                ReleaseDC(hwnd, hdc);
            }
        }
    }
    result
}

unsafe extern "system" fn settings_proc(hwnd: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if message == WM_NCCREATE {
        let create = &*(l as *const CREATESTRUCTW);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
    }
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut App;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, message, w, l);
    }
    let app = &mut *ptr;
    match message {
        WM_CREATE => {
            app.settings_window = hwnd;
            app.settings_controls(hwnd);
            0
        }
        WM_COMMAND if w & 0xffff == SAVE_SETTINGS => {
            app.apply_settings();
            0
        }
        WM_COMMAND if w & 0xffff == CHECK_RELEASE => {
            app.check_release(true);
            0
        }
        WM_COMMAND if w & 0xffff == INSTALL_INDEXER => {
            app.install_resident();
            0
        }
        WM_COMMAND if w & 0xffff == ADD_ROOT => {
            app.add_folders(app.roots_edit);
            0
        }
        WM_COMMAND if w & 0xffff == REMOVE_ROOT => {
            app.remove_folders(app.roots_edit);
            0
        }
        WM_COMMAND if w & 0xffff == ADD_EXCLUDED => {
            app.add_folders(app.excluded_edit);
            0
        }
        WM_COMMAND if w & 0xffff == REMOVE_EXCLUDED => {
            app.remove_folders(app.excluded_edit);
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            app.resume_hotkey();
            app.settings_window = null_mut();
            SetFocus(app.query);
            0
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN if l as HWND != app.hotkey_edit => {
            SetTextColor(w as HDC, FG);
            SetBkColor(w as HDC, BG);
            app.background as isize
        }
        WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX | WM_CTLCOLORSTATIC => {
            SetTextColor(w as HDC, FG);
            SetBkColor(w as HDC, INPUT_BG);
            app.input_background as isize
        }
        WM_DRAWITEM => {
            app.draw_button(l);
            1
        }
        _ => DefWindowProcW(hwnd, message, w, l),
    }
}
unsafe fn control_text(hwnd: HWND) -> String {
    let len = GetWindowTextLengthW(hwnd).max(0) as usize;
    let mut text = vec![0u16; len + 1];
    let read = GetWindowTextW(hwnd, text.as_mut_ptr(), text.len() as i32).max(0) as usize;
    String::from_utf16_lossy(&text[..read])
}
unsafe fn write_text(buffer: *mut u16, capacity: i32, text: &[u16]) {
    if buffer.is_null() || capacity <= 0 {
        return;
    }
    let written = text.len().min(capacity as usize - 1);
    std::ptr::copy_nonoverlapping(text.as_ptr(), buffer, written);
    *buffer.add(written) = 0;
}
pub(crate) fn format_size(value: Option<u64>) -> String {
    let Some(size) = value else {
        return "—".into();
    };
    if size < 1024 {
        return format!("{size} B");
    }
    let mut scaled = size as f64;
    let mut unit = "KB";
    for candidate in ["KB", "MB", "GB", "TB"] {
        scaled /= 1024.0;
        unit = candidate;
        if scaled < 1024.0 {
            break;
        }
    }
    format!("{scaled:.1} {unit}")
}
pub(crate) fn format_date(value: Option<i64>) -> String {
    value
        .and_then(|timestamp| DateTime::from_timestamp(timestamp, 0))
        .map(|date| {
            date.with_timezone(&Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| "—".into())
}

#[cfg(test)]
mod watcher_tests {
    use super::*;

    #[test]
    fn startup_replay_ready_keeps_old_rows_live_until_replacement_search_finishes() {
        fn window() -> HWND {
            let mut previous = null_mut();
            loop {
                let hwnd =
                    unsafe { FindWindowExW(null_mut(), previous, wide(CLASS).as_ptr(), null()) };
                if hwnd.is_null() {
                    return hwnd;
                }
                let mut pid = 0;
                unsafe {
                    GetWindowThreadProcessId(hwnd, &mut pid);
                }
                if pid == std::process::id() {
                    return hwnd;
                }
                previous = hwnd;
            }
        }
        fn send(hwnd: HWND, msg: u32, w: usize, l: isize) -> usize {
            let mut result = 0;
            assert_ne!(
                unsafe {
                    SendMessageTimeoutW(
                        hwnd,
                        msg,
                        w,
                        l,
                        SMTO_ABORTIFHUNG | SMTO_BLOCK,
                        1000,
                        &mut result,
                    )
                },
                0
            );
            result
        }
        fn until(mut condition: impl FnMut() -> bool) {
            let start = Instant::now();
            while !condition() {
                assert!(start.elapsed() < Duration::from_secs(10));
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        fn name(hwnd: HWND, list: HWND, row: usize) -> String {
            let mut buffer = [0u16; 128];
            let mut display: NMLVDISPINFOW = unsafe { zeroed() };
            display.hdr.hwndFrom = list;
            display.hdr.code = LVN_GETDISPINFOW;
            display.item.mask = LVIF_TEXT;
            display.item.iItem = row as i32;
            display.item.pszText = buffer.as_mut_ptr();
            display.item.cchTextMax = buffer.len() as i32;
            send(hwnd, WM_NOTIFY, RESULTS, &mut display as *mut _ as isize);
            String::from_utf16_lossy(
                &buffer[..buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len())],
            )
        }
        type Gate = Arc<(Mutex<bool>, std::sync::Condvar)>;
        struct Cleanup {
            path: PathBuf,
            environment: Option<std::ffi::OsString>,
            ui: Option<std::thread::JoinHandle<Result<(), String>>>,
            gate: Gate,
        }
        impl Drop for Cleanup {
            fn drop(&mut self) {
                *self.gate.0.lock().unwrap() = true;
                self.gate.1.notify_all();
                let hwnd = window();
                if !hwnd.is_null() {
                    unsafe {
                        PostMessageW(hwnd, WM_APP + 4, 0, 0);
                    }
                }
                if let Some(ui) = self.ui.take() {
                    let _ = ui.join();
                }
                unsafe {
                    if let Some(old) = &self.environment {
                        std::env::set_var("QUICKFIND_DATA_DIR", old);
                    } else {
                        std::env::remove_var("QUICKFIND_DATA_DIR");
                    }
                }
                if let Ok(path) = self.path.canonicalize() {
                    assert!(path.starts_with(std::env::temp_dir().canonicalize().unwrap()));
                    let _ = std::fs::remove_dir_all(path);
                }
            }
        }
        let path =
            std::env::temp_dir().join(format!("hyperfinder-startup-ready-{}", std::process::id()));
        let root = path.join("files");
        let data = path.join("data");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let mut index = Index::from_parts(
            (0..512)
                .map(|n| crate::model::Entry {
                    name: if n == 400 {
                        "old-marker.txt".into()
                    } else {
                        format!("row-{n}.txt")
                    },
                    parent: 0,
                    size: Some(1),
                    created: Some(1),
                    modified: Some(n),
                    is_dir: false,
                })
                .collect(),
            vec![root.to_string_lossy().into_owned()],
        );
        index.roots = vec![root.to_string_lossy().into_owned()];
        cache::save(&data.join("index.bin"), &index).unwrap();
        let gate: Gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let mut cleanup = Cleanup {
            path,
            environment: std::env::var_os("QUICKFIND_DATA_DIR"),
            ui: None,
            gate: gate.clone(),
        };
        unsafe {
            std::env::set_var("QUICKFIND_DATA_DIR", &data);
        }
        let ui_root = root.clone();
        cleanup.ui = Some(std::thread::spawn(move || {
            run(Settings {
                roots: vec![ui_root],
                fast_index: false,
                hotkey: "Ctrl+Alt+Shift+F20".into(),
                ..Default::default()
            })
        }));
        until(|| {
            let w = window();
            let list = unsafe { GetDlgItem(w, RESULTS as i32) };
            !list.is_null() && send(list, LVM_GETITEMCOUNT, 0, 0) == 512
        });
        let hwnd = window();
        let list = unsafe { GetDlgItem(hwnd, RESULTS as i32) };
        let query = unsafe { GetDlgItem(hwnd, QUERY as i32) };
        let workers = background_work(rayon::current_num_threads);
        let (blocked, ready) = mpsc::channel();
        let blocker = std::thread::spawn(move || {
            background_work(|| {
                rayon::scope(|scope| {
                    for _ in 0..workers {
                        let gate = gate.clone();
                        let blocked = blocked.clone();
                        scope.spawn(move |_| {
                            blocked.send(()).unwrap();
                            let _guard = gate
                                .1
                                .wait_timeout_while(
                                    gate.0.lock().unwrap(),
                                    Duration::from_secs(10),
                                    |open| !*open,
                                )
                                .unwrap();
                        });
                    }
                })
            })
        });
        for _ in 0..workers {
            ready.recv_timeout(Duration::from_secs(2)).unwrap();
        }
        index.entries.retain(|e| e.name != "old-marker.txt");
        cache::save(&data.join("index.bin"), &index).unwrap(); // Simulate the helper's committed result.
        let committed_at = std::fs::metadata(data.join("index.bin"))
            .unwrap()
            .modified()
            .unwrap();
        let replacement = Arc::new(SearchEngine::new(Arc::new(index)));
        send(
            hwnd,
            WM_APP + 60,
            0,
            Box::into_raw(Box::new(replacement)) as isize,
        );
        assert_eq!(send(list, LVM_GETITEMCOUNT, 0, 0), 512);
        assert!(
            !name(hwnd, list, 400).is_empty(),
            "startup replay froze rows outside the cached viewport"
        );
        send(query, WM_SETTEXT, 0, wide("old-marker").as_ptr() as isize);
        until(|| {
            send(list, LVM_GETITEMCOUNT, 0, 0) == 1 && name(hwnd, list, 0) == "old-marker.txt"
        });
        let selected = LVITEMW {
            stateMask: LVIS_SELECTED,
            state: LVIS_SELECTED,
            ..unsafe { zeroed() }
        };
        send(list, LVM_SETITEMSTATE, 0, &selected as *const _ as isize);
        for indexing in [false, true] {
            let mut captured: Result<Vec<crate::file_clipboard::DragFile>, String> =
                Err("not delivered".to_owned());
            send(
                hwnd,
                WM_APP + 64,
                usize::from(indexing),
                &mut captured as *mut Result<Vec<crate::file_clipboard::DragFile>, String> as isize,
            );
            let captured = captured.unwrap_or_else(|e| panic!("background work blocked drag: {e}"));
            assert_eq!(captured.len(), 1);
            assert_eq!(Path::new(&captured[0].path), root.join("old-marker.txt"));
            assert!(!captured[0].is_dir);
        }
        // Model the Shell's modal drag loop without moving any user files.
        // A prepared replacement must not change the source row mid-drag.
        send(hwnd, WM_APP + 65, 1, 0);
        let mut blocked: Result<Vec<crate::file_clipboard::DragFile>, String> = Ok(Vec::new());
        send(hwnd, WM_APP + 64, 0, &mut blocked as *mut _ as isize);
        assert!(
            blocked.is_err(),
            "a second file operation must still be blocked"
        );
        *cleanup.gate.0.lock().unwrap() = true;
        cleanup.gate.1.notify_all();
        blocker.join().unwrap();
        until(|| send(hwnd, WM_APP + 65, 2, 0) != 0);
        assert_eq!(send(list, LVM_GETITEMCOUNT, 0, 0), 1);
        assert_eq!(name(hwnd, list, 0), "old-marker.txt");
        send(hwnd, WM_APP + 65, 0, 0);
        until(|| send(list, LVM_GETITEMCOUNT, 0, 0) == 0);
        unsafe {
            PostMessageW(hwnd, WM_APP + 4, 0, 0);
        }
        cleanup.ui.take().unwrap().join().unwrap().unwrap();
        let saved = cache::load(&data.join("index.bin"), &[root]).unwrap();
        assert_eq!(saved.len(), 511);
        assert!(!saved.entries.iter().any(|e| e.name == "old-marker.txt"));
        assert_eq!(
            std::fs::metadata(data.join("index.bin"))
                .unwrap()
                .modified()
                .unwrap(),
            committed_at,
            "the GUI rewrote the cache already committed by the startup helper"
        );
    }

    #[test]
    fn hidden_window_dispatches_restore_and_worker_messages_without_dialog_navigation() {
        use std::sync::atomic::AtomicUsize;
        unsafe extern "system" fn procedure(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
            unsafe {
                if m == WM_NCCREATE {
                    let create = &*(l as *const CREATESTRUCTW);
                    SetWindowLongPtrW(h, GWLP_USERDATA, create.lpCreateParams as isize);
                }
                if matches!(m, WORK | SHELL_EVENT | WATCH_WORK) || m == WM_APP + 3 {
                    let counter = GetWindowLongPtrW(h, GWLP_USERDATA) as *const AtomicUsize;
                    (*counter).fetch_add(1, Ordering::Relaxed);
                    return 0;
                }
                DefWindowProcW(h, m, w, l)
            }
        }
        unsafe {
            let class = wide("QuickFind.HiddenMessageRegression");
            let instance = GetModuleHandleW(null());
            let wc = WNDCLASSW {
                lpfnWndProc: Some(procedure),
                hInstance: instance,
                lpszClassName: class.as_ptr(),
                ..zeroed()
            };
            assert_ne!(RegisterClassW(&wc), 0);
            let handled = AtomicUsize::new(0);
            let window = CreateWindowExW(
                0,
                class.as_ptr(),
                class.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                null_mut(),
                null_mut(),
                instance,
                &handled as *const AtomicUsize as _,
            );
            assert!(!window.is_null());
            assert_eq!(IsWindowVisible(window), 0);
            // No window is displayed and no keyboard or mouse input is sent.
            for message in [WM_APP + 3, WORK, SHELL_EVENT, WATCH_WORK] {
                assert_ne!(PostMessageW(window, message, 0, 0), 0);
                let mut msg: MSG = zeroed();
                assert_ne!(
                    PeekMessageW(&mut msg, window, message, message, PM_REMOVE),
                    0
                );
                assert!(!dialog_key_message(window, &msg));
                DispatchMessageW(&msg);
            }
            assert_eq!(handled.load(Ordering::Relaxed), 4);
            let hidden_key = MSG {
                hwnd: window,
                message: WM_KEYDOWN,
                wParam: VK_TAB as usize,
                ..zeroed()
            };
            assert!(!dialog_key_message(window, &hidden_key));
            DestroyWindow(window);
            UnregisterClassW(class.as_ptr(), instance);
        }
    }
    fn modified(path: PathBuf) -> Event {
        Event::new(EventKind::Modify(notify::event::ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(path)
    }
    #[test]
    fn notification_storm_has_one_path_and_one_wakeup() {
        let mut batch = WatchBatch::default();
        let mut wakes = 0;
        for _ in 0..100_000 {
            wakes += batch.add(modified(PathBuf::from(r"C:\data\busy.log"))) as usize;
        }
        assert_eq!(wakes, 1);
        assert_eq!(batch.paths.len(), 1);
        assert!(!batch.overflow);
        assert!(batch.bytes < MAX_WATCH_BYTES);
    }
    #[test]
    fn recovery_pool_limits_parallelism_and_runs_below_foreground_priority() {
        let (threads, priority) = background_work(|| {
            (rayon::current_num_threads(), unsafe {
                windows_sys::Win32::System::Threading::GetThreadPriority(GetCurrentThread())
            })
        });
        assert!((1..=2).contains(&threads));
        assert!(priority < 0, "recovery worker priority was {priority}");
    }
    #[test]
    fn watcher_io_paths_preserve_original_unicode_and_spelling() {
        let inbox = WatchInbox::default();
        let original = PathBuf::from("C:\\자료\\İ름\\Report.txt");
        inbox.0.lock().unwrap().add(modified(original.clone()));
        assert_eq!(inbox.take().unwrap()[0].paths, [original.clone()]);
        {
            let mut batch = inbox.0.lock().unwrap();
            batch.roots = vec![PathBuf::from("C:\\자료\\İ름")];
            for n in 0..6000 {
                batch.add(modified(original.with_file_name(format!("보고서-{n}.txt"))));
            }
            assert!(batch.compacted && !batch.overflow);
        }
        assert_eq!(
            inbox.take().unwrap()[0].paths,
            [PathBuf::from("C:\\자료\\İ름")]
        );
    }
    #[test]
    fn distinct_notification_storm_stops_at_a_fixed_memory_bound() {
        let mut batch = WatchBatch::default();
        let mut wakes = 0;
        for n in 0..100_000 {
            wakes += batch.add(modified(PathBuf::from(format!(r"C:\data\{n}.tmp")))) as usize;
        }
        assert_eq!(wakes, 1);
        assert!(!batch.overflow);
        assert!(batch.compacted);
        assert_eq!(batch.paths.len(), 1);
        assert_eq!(batch.paths.get(Path::new(r"c:\data")), Some(&true));
        assert!(batch.bytes < MAX_WATCH_BYTES);
    }
    #[test]
    fn scoped_storm_preserves_siblings_and_never_widens_above_search_roots() {
        let mut batch = WatchBatch {
            roots: vec![r"c:\work".into(), r"d:\docs".into()],
            ..Default::default()
        };
        for n in 0..12_000 {
            batch.add(modified(PathBuf::from(format!(r"C:\work\build\{n}.tmp"))));
        }
        batch.add(modified(r"D:\docs\report.txt".into()));
        assert_eq!(batch.paths.len(), 2);
        assert_eq!(batch.paths.get(Path::new(r"c:\work\build")), Some(&true));
        assert_eq!(batch.paths.get(Path::new(r"d:\docs")), Some(&true));
        batch.add(modified(r"C:\work".into()));
        assert_eq!(batch.paths.get(Path::new(r"c:\work")), Some(&true));
        assert!(!batch.paths.contains_key(Path::new(r"c:\")));
        assert!(!batch.overflow);
    }
    #[test]
    fn a_new_build_directory_does_not_promote_its_storm_to_the_search_root() {
        let mut batch = WatchBatch {
            roots: vec![r"c:\work".into()],
            ..Default::default()
        };
        batch.add(
            Event::new(EventKind::Create(notify::event::CreateKind::Any))
                .add_path(r"C:\work\build".into()),
        );
        for n in 0..8000 {
            batch.add(
                Event::new(EventKind::Create(notify::event::CreateKind::Any))
                    .add_path(format!(r"C:\work\build\{n}.tmp").into()),
            );
        }
        assert!(batch.compacted && !batch.overflow);
        assert_eq!(batch.paths.len(), 1);
        assert_eq!(batch.paths.get(Path::new(r"c:\work\build")), Some(&true));
        batch.add(modified(r"C:\work\build".into()));
        assert_eq!(batch.paths.len(), 1);
        assert_eq!(batch.paths.get(Path::new(r"c:\work\build")), Some(&true));
        assert!(!batch.paths.contains_key(Path::new(r"c:\work")));
    }
    #[test]
    fn widely_distributed_storm_is_bounded_without_losing_paths() {
        let mut batch = WatchBatch {
            roots: vec![r"c:\work".into()],
            ..Default::default()
        };
        for n in 0..12_000 {
            batch.add(modified(PathBuf::from(format!(
                r"C:\work\project-{n}\out\a.tmp"
            ))));
        }
        assert!(batch.compacted && !batch.overflow);
        assert!(batch.paths.len() <= MAX_DIRTY_FOLDERS);
        for n in 0..12_000 {
            let path = PathBuf::from(format!(r"c:\work\project-{n}\out\a.tmp"));
            assert!(path.ancestors().any(|p| batch.paths.get(p) == Some(&true)));
        }
    }
    #[test]
    fn large_scope_merge_covers_children_and_keeps_independent_roots() {
        let mut batch = WatchBatch {
            roots: vec![r"c:\work".into(), r"d:\other".into()],
            ..Default::default()
        };
        batch.add(modified(r"D:\Other\Keep\one.txt".into()));
        let changes: Vec<PathBuf> = (0..6000)
            .map(|i| format!(r"C:\Work\Group-{}\nested-{}\out\item.tmp", i % 100, i).into())
            .collect();
        for path in &changes {
            batch.add(modified(path.clone()));
        }
        assert!(batch.compacted && !batch.overflow);
        assert!(batch.paths.len() <= MAX_DIRTY_FOLDERS && batch.bytes <= MAX_WATCH_BYTES);
        assert_eq!(
            batch.originals.get(Path::new(r"d:\other\keep")).unwrap(),
            Path::new(r"D:\Other\Keep")
        );
        for path in &changes {
            assert!(
                watch_key(path)
                    .ancestors()
                    .any(|p| batch.paths.get(p) == Some(&true))
            );
        }
        for scope in batch.paths.keys() {
            assert!(batch.roots.iter().any(|root| scope.starts_with(root)));
            assert!(
                !scope
                    .ancestors()
                    .skip(1)
                    .any(|p| batch.paths.contains_key(p))
            );
        }
    }
    #[test]
    fn full_recovery_cooldown_does_not_delay_partial_followups() {
        let inbox = WatchInbox::default();
        inbox.recovery_finished();
        inbox
            .0
            .lock()
            .unwrap()
            .add(modified(r"c:\data\later.txt".into()));
        assert!(inbox.delay_ms(true) <= 900);
        assert!(inbox.take().is_ok());
        inbox.0.lock().unwrap().add(Event::new(EventKind::Any));
        assert!(inbox.delay_ms(true) > 29_000);
        let (_, _, reconnect, full) = inbox.take_work();
        assert!(reconnect && full);
        inbox.0.lock().unwrap().add(Event::new(EventKind::Any));
        assert!(inbox.delay_ms(false) > 29_000);
    }
    #[test]
    fn overflow_is_consumed_and_new_changes_are_collected_during_recovery() {
        let inbox = WatchInbox::default();
        inbox.0.lock().unwrap().add(Event::new(EventKind::Any));
        assert!(inbox.take().is_err());
        assert!(inbox.is_empty());
        assert!(
            inbox
                .0
                .lock()
                .unwrap()
                .add(modified(PathBuf::from(r"C:\data\new.txt")))
        );
        let events = inbox.take().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].paths, [PathBuf::from(r"C:\data\new.txt")]);
        assert!(inbox.is_empty());
        inbox.retry_rescan();
        assert!(inbox.delay_ms(false) > 29_000);
        assert!(
            !inbox
                .0
                .lock()
                .unwrap()
                .add(modified(PathBuf::from(r"C:\data\later.txt")))
        );
        assert!(inbox.delay_ms(true) > 29_000);
        assert!(inbox.take().is_err());
        assert!(inbox.is_empty());
    }

    #[test]
    fn previous_snapshot_remains_searchable_during_recovery_and_after_failure() {
        let root =
            std::env::temp_dir().join(format!("hyperfinder-snapshot-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("keep.txt"), b"keep").unwrap();
        let previous = Arc::new(SearchEngine::new(Arc::new(
            indexer::scan(&[root.clone()], &AtomicBool::new(false), |_| {}).unwrap(),
        )));
        std::fs::write(root.join("new.txt"), b"new").unwrap();
        let (started, wait_started) = mpsc::channel();
        let (resume, wait_resume) = mpsc::channel();
        let snapshot = previous.clone();
        let worker = std::thread::spawn(move || {
            let once = AtomicBool::new(false);
            refresh_snapshot(
                snapshot,
                Err("overflow".into()),
                &AtomicBool::new(false),
                |_| {
                    if !once.swap(true, Ordering::Relaxed) {
                        started.send(()).unwrap();
                        wait_resume.recv_timeout(Duration::from_secs(10)).unwrap();
                    }
                },
            )
        });
        wait_started.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(
            previous
                .search("keep", &SearchOptions::default())
                .unwrap()
                .rows
                .len(),
            1
        );
        assert_eq!(
            previous
                .search("new", &SearchOptions::default())
                .unwrap()
                .rows
                .len(),
            0
        );
        resume.send(()).unwrap();
        let (current, changed) = worker.join().unwrap().unwrap();
        assert!(changed);
        assert_eq!(
            current
                .search("new", &SearchOptions::default())
                .unwrap()
                .rows
                .len(),
            1
        );
        assert_eq!(previous.index().len(), 1);
        assert!(
            refresh_snapshot(
                previous.clone(),
                Err("overflow".into()),
                &AtomicBool::new(true),
                |_| {}
            )
            .is_err()
        );
        assert_eq!(
            previous
                .search("keep", &SearchOptions::default())
                .unwrap()
                .rows
                .len(),
            1
        );
        let path = root.canonicalize().unwrap();
        assert!(path.starts_with(std::env::temp_dir().canonicalize().unwrap()));
        std::fs::remove_dir_all(path).unwrap();
    }
    #[test]
    fn coalescing_preserves_recursive_rename_refresh() {
        let path = PathBuf::from(r"c:\data\folder");
        let mut batch = WatchBatch::default();
        batch.add(modified(path.clone()));
        batch.add(
            Event::new(EventKind::Modify(notify::event::ModifyKind::Name(
                notify::event::RenameMode::Both,
            )))
            .add_path(path.clone()),
        );
        batch.add(modified(path.clone()));
        assert_eq!(batch.paths.get(&path), Some(&true));
    }
    #[test]
    fn background_coalescing_has_a_fixed_deadline() {
        let inbox = WatchInbox::default();
        {
            let mut state = inbox.0.lock().unwrap();
            state.started = Some(Instant::now());
        }
        assert!(inbox.delay_ms(false) > inbox.delay_ms(true));
        {
            let mut state = inbox.0.lock().unwrap();
            state.started = Some(Instant::now() - Duration::from_secs(20));
        }
        assert_eq!(inbox.delay_ms(false), 1);
        assert_eq!(inbox.delay_ms(true), 1);
    }
    fn restored_view_fixture() -> (SearchEngine, SavedView) {
        let entries = [("report.txt", 1), ("new.txt", 0), ("report.txt", 0)]
            .into_iter()
            .map(|(name, parent)| crate::model::Entry {
                name: name.into(),
                parent,
                size: Some(1),
                created: Some(1),
                modified: Some(2),
                is_dir: false,
            })
            .collect();
        let engine = SearchEngine::new(Arc::new(Index {
            entries,
            folders: vec![r"C:\A".into(), r"C:\B".into()].into(),
            ..Default::default()
        }));
        let mut settings = Settings::default();
        settings.query = "report".into();
        let view = SavedView {
            top: 4,
            row_height: 22,
            selected: Some(RowTarget {
                name: "report.txt".into(),
                parent: r"C:\A".into(),
            }),
            selection: vec![selection_identity(r"C:\A", "report.txt")].into(),
            selection_parents: vec![r"C:\A".to_owned()].into(),
            selection_mark: Some(RowTarget {
                parent: r"C:\A".into(),
                name: "report.txt".into(),
            }),
            anchor: Some(RowTarget {
                name: "report.txt".into(),
                parent: r"C:\B".into(),
            }),
            settings,
        };
        (engine, view)
    }
    #[test]
    fn view_identity_survives_row_id_remap_and_duplicate_filenames() {
        let (engine, view) = restored_view_fixture();
        let new_rows = RowOrder::from(vec![1, 2, 0]);
        let restored = view.locate(&engine, &new_rows);
        assert_eq!(restored.selected, Some(1));
        assert_eq!(restored.selection, vec![1]);
        assert_eq!(restored.selection_mark, Some(1));
        assert_eq!(restored.top, 2);
        assert_eq!(
            engine
                .index()
                .full_path(new_rows[restored.selected.unwrap()] as usize),
            r"C:\A\report.txt"
        );
        assert_eq!(
            engine.index().full_path(new_rows[restored.top] as usize),
            r"C:\B\report.txt"
        );
    }
    #[test]
    fn multiple_selection_keeps_matching_identities_and_drops_deleted_files() {
        let (engine, mut view) = restored_view_fixture();
        let mut selection = vec![
            selection_identity(r"C:\A", "report.txt"),
            selection_identity(r"C:\B", "report.txt"),
            selection_identity(r"C:\A", "deleted.txt"),
        ];
        selection.sort_unstable();
        view.selection = selection.into();
        view.selection_parents = vec![r"C:\A".into(), r"C:\B".into()].into();
        assert_eq!(
            view.locate(&engine, &RowOrder::from(vec![1, 2, 0]))
                .selection,
            vec![1, 2]
        );
    }
    #[test]
    fn sparse_view_restoration_preserves_duplicate_identity_positions_and_filtered_results() {
        let (original, mut view) = restored_view_fixture();
        let mut index = original.index().as_ref().clone();
        let duplicate = index.entry(2).to_owned();
        index.entries.push(duplicate.clone());
        index.entries.push(crate::model::Entry {
            name: "REPORT.txt".into(),
            ..duplicate
        });
        let engine = SearchEngine::new(Arc::new(index));
        view.anchor.as_mut().unwrap().parent = "c:/b/".into();
        let mut selected = vec![
            selection_identity(r"C:\A", "report.txt"),
            selection_identity(r"C:\B", "report.txt"),
        ];
        selected.sort_unstable();
        view.selection = selected.into();
        view.selection_parents = vec![r"C:\A".into(), r"C:\B".into()].into();
        for descending in [true, false] {
            view.settings.descending = descending;
            let options = SearchOptions {
                sort: view.settings.sort,
                descending,
                ..Default::default()
            };
            for query in ["report", "new", "none"] {
                let rows = RowOrder::from(engine.search(query, &options).unwrap().rows);
                let expected = view.locate_by_scan(&engine, &rows);
                let actual = view.locate_sparse(&engine, &rows);
                assert_eq!(actual.top, expected.top);
                assert_eq!(actual.selected, expected.selected);
                assert_eq!(actual.selection_mark, expected.selection_mark);
                assert_eq!(actual.selection, expected.selection);
                if query == "report" {
                    assert_eq!(actual.selection.len(), 3);
                }
            }
        }
    }
    #[test]
    fn query_or_sort_changes_reset_saved_view() {
        let (_, view) = restored_view_fixture();
        assert!(view.matches(&view.settings));
        let mut edited = view.settings.clone();
        edited.query = "new query".into();
        assert!(!view.matches(&edited));
        let mut edited = view.settings.clone();
        edited.sort = SortField::Name;
        assert!(!view.matches(&edited));
        let mut edited = view.settings.clone();
        edited.descending = !edited.descending;
        assert!(!view.matches(&edited));
    }
    #[test]
    fn first_page_remains_at_top_when_newer_files_arrive() {
        let (engine, mut view) = restored_view_fixture();
        view.top = 0;
        view.anchor = None;
        let restored = view.locate(&engine, &RowOrder::from(vec![1, 2, 0]));
        assert_eq!(restored.top, 0);
    }
    #[test]
    fn frozen_copy_paths_are_bounded_and_keep_original_identity() {
        let row = |path: String| CachedRow {
            path,
            ..Default::default()
        };
        let mut copies = FrozenCopies::default();
        assert!(copies.insert(0, row(r"C:\old\report.txt".into())));
        assert!(copies.insert(0, row(r"C:\different\report.txt".into())));
        assert_eq!(copies.paths[&0].path, r"C:\old\report.txt");
        for item in 1..10_000 {
            copies.insert(item, row(format!(r"C:\files\{item}.txt")));
        }
        assert_eq!(copies.paths.len(), MAX_FROZEN_COPY_PATHS);
        assert!(copies.bytes <= MAX_FROZEN_COPY_BYTES);
        let mut copies = FrozenCopies::default();
        assert!(!copies.insert(0, row("x".repeat(MAX_FROZEN_COPY_BYTES + 1))));
        for item in 0..1000 {
            copies.insert(item, row("x".repeat(16 * 1024)));
        }
        assert!(!copies.paths.is_empty());
        assert!(copies.paths.len() < MAX_FROZEN_COPY_PATHS);
        assert!(copies.bytes <= MAX_FROZEN_COPY_BYTES);
    }
    #[test]
    fn cache_flush_separates_save_batches_and_acknowledges_after_write() {
        let (sender, receiver) = mpsc::channel();
        let (reply, flushed) = mpsc::channel();
        for version in [1, 2] {
            sender
                .send(CacheRequest::Save(Arc::new(Index {
                    built_at: version,
                    ..Index::default()
                })))
                .unwrap();
        }
        sender.send(CacheRequest::Flush(reply)).unwrap();
        for version in [3, 4] {
            sender
                .send(CacheRequest::Save(Arc::new(Index {
                    built_at: version,
                    ..Index::default()
                })))
                .unwrap();
        }
        sender.send(CacheRequest::Stop).unwrap();
        let mut written = Vec::new();
        run_cache_requests(receiver, |index| {
            if index.built_at == 2 {
                assert!(flushed.try_recv().is_err());
            }
            if index.built_at == 4 {
                assert!(flushed.try_recv().is_ok());
            }
            written.push(index.built_at);
        });
        assert_eq!(written, [2, 4]);
    }
    #[test]
    fn cache_flush_without_a_save_and_stop_after_flush_complete() {
        let (sender, receiver) = mpsc::channel();
        let (reply, flushed) = mpsc::channel();
        sender.send(CacheRequest::Flush(reply)).unwrap();
        sender.send(CacheRequest::Stop).unwrap();
        run_cache_requests(receiver, |_| panic!("no save was queued"));
        assert!(flushed.try_recv().is_ok());
    }
    #[test]
    fn cache_stop_does_not_acknowledge_a_later_flush() {
        let (sender, receiver) = mpsc::channel();
        let (reply, flushed) = mpsc::channel();
        sender.send(CacheRequest::Stop).unwrap();
        sender.send(CacheRequest::Flush(reply)).unwrap();
        run_cache_requests(receiver, |_| panic!("no save was queued"));
        assert_eq!(flushed.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }
}
