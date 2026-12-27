//! Main window: directory pickers, replay list and match detail windows.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use eframe::egui::{
    self, Align, Button, Color32, ComboBox, Grid, Id, Layout, RichText, ScrollArea, Sense,
    TextEdit, Ui,
};

use crate::core::{PlayerGeniusInfo, ReplayInfo};

#[cfg(test)]
use super::analysis_image::player_color;
use super::analysis_image::{AnalysisImageKind, next_player_color, players_with_colors};
use super::config::Config;
use super::jobs::{Job, Msg, Worker};
use super::maps::{MapCache, MapStatus, MapStyle};
use super::projection::{FitMode, Projection, Rotation};

/// Maximum number of activity log lines kept in memory.
const MAX_LOG_LINES: usize = 500;
/// Placeholder status while the map picture is being decoded in the background.
const MAP_LOADING_TEXT: &str = "地图图片加载中…";
/// Display order of the raw action kinds in the player panel.
const ACTION_KIND_ORDER: &[&str] = &[
    "et=44 道具",
    "et=54 技能",
    "et=448 技能能量",
    "et=60 Buff",
    "et=73 得分",
    "et=79 状态",
    "et=1250 进度",
    "et=311 密码机",
    "RPC",
    "et=89 位置",
    "et=47 追击",
    "et=426 发言",
    "et=10056 表情",
];
/// Repaint cadence while a background job is running.
const REPAINT_INTERVAL: Duration = Duration::from_millis(120);
/// Playback targets ~60 FPS: the replay data is ~10 Hz, so a fixed 16.7 ms
/// cadence looks smooth while leaving half a frame of CPU/GPU headroom for
/// input and background jobs (and avoiding a 120 FPS repaint storm).
const PLAYBACK_REPAINT: Duration = Duration::from_micros(16_667);
const COLOR_SUCCESS: Color32 = Color32::from_rgb(126, 211, 143);
const COLOR_WARNING: Color32 = Color32::from_rgb(236, 191, 100);
const COLOR_DANGER: Color32 = Color32::from_rgb(240, 122, 122);
/// Locks the shared app state, recovering the guard if a previous holder panicked.
fn lock_app(shared: &Arc<Mutex<App>>) -> std::sync::MutexGuard<'_, App> {
    shared.lock().unwrap_or_else(|poison| poison.into_inner())
}

fn detail_viewport_id() -> egui::ViewportId {
    egui::ViewportId::from_hash_of("idv_replay_detail")
}

fn analysis_viewport_id() -> egui::ViewportId {
    egui::ViewportId::from_hash_of("idv_replay_analysis")
}

fn map_viewport_id() -> egui::ViewportId {
    egui::ViewportId::from_hash_of("idv_replay_map")
}

/// Recently shown map pictures kept decoded and uploaded.
const MAP_CACHE_LIMIT: usize = 4;
/// Zoom range of the standalone map viewport (1.0 = fit to window).
const MAP_MIN_ZOOM: f32 = 1.0;
const MAP_MAX_ZOOM: f32 = 8.0;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SortKey {
    Date,
    Escapes,
    Map,
    Mode,
    Folder,
}

#[derive(Clone, PartialEq, Eq)]
struct RebuildKey {
    query: String,
    filter: ResultFilter,
    sort: SortKey,
    sort_desc: bool,
    only_errors: bool,
    rows_len: usize,
}

impl SortKey {
    fn label(self) -> &'static str {
        match self {
            SortKey::Date => "按时间",
            SortKey::Escapes => "按逃生数",
            SortKey::Map => "按地图",
            SortKey::Mode => "按模式",
            SortKey::Folder => "按哈希",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ResultFilter {
    All,
    High,
    Low,
}

impl ResultFilter {
    fn label(self) -> &'static str {
        match self {
            ResultFilter::All => "全部结果",
            ResultFilter::High => "逃生 3–4",
            ResultFilter::Low => "逃生 0–2",
        }
    }
}

pub struct Row {
    pub info: ReplayInfo,
    pub folder: PathBuf,
    size: Option<u64>,
    hay: String,
    date_key: (i64, i64, String),
}

#[derive(Clone)]
pub enum PlayersState {
    Loading,
    /// Shared so the immediate-mode windows can clone the state every frame
    /// without copying the players' talent pages.
    Ready(Arc<Vec<PlayerGeniusInfo>>),
    Failed(String),
}

#[derive(Clone, Copy)]
enum LogLevel {
    Info,
    Success,
    Warning,
    Error,
}

impl LogLevel {
    fn color(self) -> Color32 {
        match self {
            LogLevel::Info => Color32::from_rgb(198, 203, 214),
            LogLevel::Success => COLOR_SUCCESS,
            LogLevel::Warning => COLOR_WARNING,
            LogLevel::Error => COLOR_DANGER,
        }
    }
}

struct LogEntry {
    level: LogLevel,
    text: String,
}

/// Cached special analysis overlay texture bound to one battle log/map/view.
struct OverlayCache {
    log: Arc<crate::battle_log::BattleLog>,
    map_key: (String, MapStyle, usize),
    kind: AnalysisImageKind,
    bounds_bits: [u64; 4],
    rotation: Rotation,
    mirror_x: bool,
    fit: FitMode,
    /// Which map viewport owns this texture (0 = analysis panel, 1 = detached
    /// map window); the two views keep separate crops cached during playback.
    surface: u8,
    map_size: [usize; 2],
    crop: super::analysis_image::OverlayCrop,
    texture: egui::TextureHandle,
}

/// Battle snapshot decode state for the analysis window.
#[derive(Clone)]
enum BattleState {
    Loading,
    Ready(Arc<crate::battle_log::BattleLog>),
    Failed(String),
}

/// Raw actions of one kind for one player, stored as indices into
/// [`crate::battle_log::BattleLog::actions`] so the panel never scans or clones
/// the full action list per frame.
#[derive(Default)]
struct ActionKindGroup {
    kind: &'static str,
    rows: Vec<u32>,
    /// Preformatted `kind (count)` header for the collapsing header.
    header: String,
    /// Width the wrapped-row offsets were measured at; negative = not yet.
    layout_width: f32,
    /// Prefix offsets of wrapped row heights (`rows.len() + 1` entries).
    row_offsets: Vec<f32>,
}

/// Actions attributed to one uid (`0` = unassigned / global events).
struct UidActionGroup {
    uid: i64,
    total: usize,
    /// Preformatted player header (`● name  role · N 条行为`).
    header: String,
    kinds: Vec<ActionKindGroup>,
}

/// Per-battle action grouping built once per decoded log; replaces per-frame
/// filtering of every action for every player.
#[derive(Default)]
struct ActionIndex {
    log: Option<Arc<crate::battle_log::BattleLog>>,
    groups: Vec<UidActionGroup>,
    shard_summary: String,
    missing_text: Option<String>,
    world_bounds_bits: [u64; 4],
    world_text: String,
    /// Preformatted total duration for the timeline transport row.
    duration_text: String,
    /// Preformatted marker buttons (`t`, `m:ss label`) under the scrubber.
    marker_rows: Vec<(f64, String)>,
    /// Preformatted ruler ticks (`t`, `m:ss`) for the timeline.
    ruler_ticks: Vec<(f64, String)>,
}

impl ActionIndex {
    fn ensure(&mut self, log: &Arc<crate::battle_log::BattleLog>) {
        if self
            .log
            .as_ref()
            .is_some_and(|cached| Arc::ptr_eq(cached, log))
        {
            return;
        }
        self.log = Some(log.clone());
        self.groups.clear();
        let ok = log
            .shards
            .iter()
            .filter(|shard| shard.problem.is_none())
            .count();
        self.shard_summary = format!(
            "分片 {}（成功 {}），玩家轨迹 {}",
            log.shards.len(),
            ok,
            log.players.len()
        );
        self.missing_text =
            (!log.missing.is_empty()).then(|| format!("缺失分片：{:?}", log.missing));
        self.world_bounds_bits = [0; 4];
        for (index, action) in log.actions.iter().enumerate() {
            let uid_position = match self.groups.iter().position(|group| group.uid == action.uid) {
                Some(position) => position,
                None => {
                    self.groups.push(UidActionGroup {
                        uid: action.uid,
                        total: 0,
                        header: String::new(),
                        kinds: Vec::new(),
                    });
                    self.groups.len() - 1
                }
            };
            let group = &mut self.groups[uid_position];
            group.total += 1;
            let kind_position = match group.kinds.iter().position(|kind| kind.kind == action.kind) {
                Some(position) => position,
                None => {
                    group.kinds.push(ActionKindGroup {
                        kind: action.kind,
                        rows: Vec::new(),
                        header: String::new(),
                        layout_width: -1.0,
                        row_offsets: Vec::new(),
                    });
                    group.kinds.len() - 1
                }
            };
            group.kinds[kind_position].rows.push(index as u32);
        }
        for group in &mut self.groups {
            group.kinds.sort_by_key(|kind| {
                ACTION_KIND_ORDER
                    .iter()
                    .position(|known| *known == kind.kind)
                    .unwrap_or(ACTION_KIND_ORDER.len())
            });
            for kind in &mut group.kinds {
                kind.header = format!("{} ({})", kind.kind, kind.rows.len());
            }
            let player = log.players.iter().find(|player| player.uid == group.uid);
            let name = player.map(|player| player.name.as_str()).unwrap_or("");
            let role = player
                .map(|player| role_label(player.unit_type))
                .unwrap_or("求生者");
            group.header = if group.total == 0 {
                format!("● {name}  {role}")
            } else {
                format!("● {name}  {role} · {} 条行为", group.total)
            };
        }
        // Timeline texts only depend on the log, so build them once here
        // instead of formatting strings on every repaint.
        self.duration_text.clear();
        crate::battle_log::BattleLog::push_time(&mut self.duration_text, log.duration);
        self.marker_rows.clear();
        for marker in log.markers.iter().filter(|marker| marker.t >= 0.0).take(8) {
            let mut text = String::with_capacity(16);
            crate::battle_log::BattleLog::push_time(&mut text, marker.t);
            text.push(' ');
            text.push_str(&marker_label(&marker.kind));
            self.marker_rows.push((marker.t, text));
        }
        self.ruler_ticks.clear();
        let start = log.first_time();
        let end = log.duration;
        let span = (end - start).max(0.1);
        let step = if span > 600.0 {
            120.0
        } else if span > 300.0 {
            60.0
        } else {
            30.0
        };
        let mut t = (start / step).ceil() * step;
        while t <= end + 0.001 {
            let mut text = String::with_capacity(8);
            crate::battle_log::BattleLog::push_time(&mut text, t);
            self.ruler_ticks.push((t, text));
            t += step;
        }
    }

    fn group(&self, uid: i64) -> Option<&UidActionGroup> {
        self.groups.iter().find(|group| group.uid == uid)
    }

    fn group_mut(&mut self, uid: i64) -> Option<&mut UidActionGroup> {
        self.groups.iter_mut().find(|group| group.uid == uid)
    }

    /// Formatted world-bounds line, recomputed only when the map frame changes.
    fn world_text(&mut self, bounds: (f64, f64, f64, f64)) -> &str {
        let bits = [
            bounds.0.to_bits(),
            bounds.1.to_bits(),
            bounds.2.to_bits(),
            bounds.3.to_bits(),
        ];
        if self.world_bounds_bits != bits {
            self.world_bounds_bits = bits;
            self.world_text = format!(
                "世界范围 x {:.0}..{:.0}  z {:.0}..{:.0}（按地图固定，源自游戏地图配置）",
                bounds.0, bounds.1, bounds.2, bounds.3
            );
        }
        &self.world_text
    }
}

pub struct App {
    pub config: Config,
    worker: Worker,
    rows: Vec<Row>,
    shown: Vec<usize>,
    selected: Option<usize>,
    query: String,
    filter: ResultFilter,
    sort: SortKey,
    sort_desc: bool,
    only_errors: bool,
    shown_key: Option<RebuildKey>,
    busy: Option<String>,
    status: String,
    logs: Vec<LogEntry>,
    players: HashMap<PathBuf, PlayersState>,
    detail_index: Option<usize>,
    detail_open: bool,
    analysis_open: bool,
    analysis_needs_show: bool,
    /// Optional standalone map viewport (alternative view; closed by default).
    map_window_open: bool,
    /// Whether the optional map viewport still needs its initial show.
    map_needs_show: bool,
    /// Zoom factor of the standalone map view (1.0 = fit whole map).
    map_zoom: f32,
    /// Pan offset in screen points from the map viewport's center.
    map_pan: egui::Vec2,
    /// Decoded map overview for the analysis window.
    map_cache: Option<MapCache>,
    /// Small LRU of map pictures already decoded and uploaded; toggling
    /// floors/styles or reopening the analysis window reuses the texture.
    map_caches: Vec<MapCache>,
    /// Cache keys currently being decoded by the map prefetch job.
    prefetching: HashSet<(String, MapStyle, usize)>,
    /// Map name whose floor/radar prefetch has already been scheduled.
    prefetch_checked: Option<String>,
    /// Battle snapshot decode for the analysis window.
    battle: Option<BattleState>,
    /// Last decoded battle log keyed by replay folder; reopening the analysis
    /// window for the same replay does not decode the shards again.
    battle_cache: Option<(PathBuf, Arc<crate::battle_log::BattleLog>)>,
    /// Folder name of the replay shown in the analysis window (title text).
    analysis_folder_name: String,
    /// Selected special analysis picture overlaid on the map.
    analysis_image: AnalysisImageKind,
    /// Wrap raw behavior rows onto multiple lines; `false` keeps the
    /// single-line truncated view as an alternative.
    action_wrap: bool,
    /// Cached per-uid action grouping for the analysis player panel.
    action_index: ActionIndex,
    /// Cached texture for the current special analysis picture.
    overlay_caches: Vec<OverlayCache>,
    /// Battle time currently selected by the scrubber, in seconds.
    battle_time: f64,
    /// Whether the scrubber is playing back automatically.
    playing: bool,
    /// Last frame time, used to advance playback at a real-time rate.
    last_tick: Option<std::time::Instant>,
    /// Map name of the replay shown in the analysis window, for the world frame.
    /// Shared so per-frame reads clone an `Arc` instead of allocating a String.
    analysis_map_name: Option<Arc<str>>,
    /// Rounded second of the cached current-time clock text.
    clock_key: i64,
    /// Cached `m:ss` text of the current battle time.
    clock_text: String,
    /// Which rendering of the map to show: detail (default) or the realistic
    /// radar texture as an alternate / fallback.
    map_style: MapStyle,
    /// Selected detail floor index (0 = 户外).
    map_floor: usize,
    /// Optional overrides for the picture transform; the default matches
    /// the game's map orientation (+x right, +z up, no mirror, stretched).
    rotation: Rotation,
    mirror_x: bool,
    fit: FitMode,
    player_detail: Option<PlayerGeniusInfo>,
    /// Cached formatted map/zoom labels so steady-state repaints do not
    /// allocate or format text that has not changed.
    zoom_percent: i32,
    zoom_label: String,
    map_footer_key: Option<(String, MapStyle, usize, bool)>,
    map_footer_text: String,
    /// Initial viewport sizes are fixed when a window opens so `show_viewport_immediate`
    /// does not emit size-change commands on every frame.
    analysis_initial_size: Option<egui::Vec2>,
    map_initial_size: Option<egui::Vec2>,
    /// Window titles are formatted once per open; the per-frame viewport
    /// builder only clones the cached text instead of re-running `format!`.
    analysis_title: Option<String>,
    map_title: Option<String>,
    /// Weak handle to the shared state, set by [`App::into_shared`]; deferred
    /// viewport callbacks upgrade it to reach the same app state.
    self_handle: Weak<Mutex<App>>,
}

impl App {
    /// Wraps the app in the shared handle used by deferred viewport callbacks.
    pub fn into_shared(self) -> Arc<Mutex<App>> {
        let shared = Arc::new(Mutex::new(self));
        lock_app(&shared).self_handle = Arc::downgrade(&shared);
        shared
    }

    /// Empty application state around the loaded config and background worker.
    fn blank(config: Config, worker: Worker) -> App {
        App {
            config,
            worker,
            rows: Vec::new(),
            shown: Vec::new(),
            selected: None,
            query: String::new(),
            filter: ResultFilter::All,
            sort: SortKey::Date,
            sort_desc: true,
            only_errors: false,
            shown_key: None,
            busy: None,
            status: String::new(),
            logs: Vec::new(),
            players: HashMap::new(),
            detail_index: None,
            detail_open: false,
            analysis_open: false,
            analysis_needs_show: false,
            map_window_open: false,
            map_needs_show: false,
            map_zoom: MAP_MIN_ZOOM,
            map_pan: egui::Vec2::ZERO,
            map_cache: None,
            map_caches: Vec::new(),
            prefetching: HashSet::new(),
            prefetch_checked: None,
            battle: None,
            battle_cache: None,
            analysis_folder_name: String::new(),
            analysis_image: AnalysisImageKind::Live,
            action_wrap: true,
            action_index: ActionIndex::default(),
            overlay_caches: Vec::new(),
            battle_time: 0.0,
            playing: false,
            last_tick: None,
            analysis_map_name: None,
            clock_key: i64::MIN,
            clock_text: String::new(),
            map_style: MapStyle::Detail,
            map_floor: 0,
            rotation: Rotation::None,
            mirror_x: false,
            fit: FitMode::Stretch,
            player_detail: None,
            zoom_percent: 100,
            zoom_label: "100%".to_string(),
            map_footer_key: None,
            map_footer_text: String::new(),
            analysis_initial_size: None,
            map_initial_size: None,
            analysis_title: None,
            map_title: None,
            self_handle: Weak::new(),
        }
    }

    pub fn new(creation_context: &eframe::CreationContext<'_>) -> App {
        super::fonts::install(&creation_context.egui_ctx);
        creation_context.egui_ctx.set_visuals(egui::Visuals::dark());
        let config = Config::load();
        let worker = Worker::spawn(creation_context.egui_ctx.clone());
        let mut app = App::blank(config, worker);
        if app.root().is_some() {
            app.refresh();
        }
        app
    }

    pub fn root(&self) -> Option<PathBuf> {
        let path = PathBuf::from(self.config.root.trim());
        path.is_dir().then_some(path)
    }

    pub fn is_busy(&self) -> bool {
        self.busy.is_some()
    }

    fn selected_row(&self) -> Option<&Row> {
        self.selected.and_then(|index| self.rows.get(index))
    }

    fn can_export_selected(&self) -> bool {
        self.selected_row().is_some_and(|row| !row.info.is_error())
    }

    fn can_export_all(&self) -> bool {
        self.rows.iter().any(|row| !row.info.is_error())
    }

    fn push_log(&mut self, level: LogLevel, text: impl Into<String>) {
        self.logs.push(LogEntry {
            level,
            text: text.into(),
        });
        if self.logs.len() > MAX_LOG_LINES {
            let overflow = self.logs.len() - MAX_LOG_LINES;
            self.logs.drain(..overflow);
        }
    }

    fn notify(&mut self, level: LogLevel, text: impl Into<String>) {
        let text = text.into();
        self.status = text.clone();
        self.push_log(level, text);
    }

    fn ensure_players(&mut self, index: usize) {
        let Some(row) = self.rows.get(index) else {
            return;
        };
        if row.info.is_error() {
            return;
        }
        let folder = row.folder.clone();
        if self.players.contains_key(&folder) {
            return;
        }
        self.players.insert(folder.clone(), PlayersState::Loading);
        self.worker.submit(Job::Players(folder));
    }

    fn open_detail(&mut self, index: usize) {
        self.selected = Some(index);
        self.detail_index = Some(index);
        self.detail_open = true;
        self.player_detail = None;
        self.ensure_players(index);
    }

    fn close_detail(&mut self) {
        self.detail_index = None;
        self.detail_open = false;
        self.analysis_open = false;
        self.analysis_needs_show = false;
        self.map_window_open = false;
        self.map_needs_show = false;
        self.map_cache = None;
        self.overlay_caches.clear();
        self.battle = None;
        self.player_detail = None;
        self.analysis_initial_size = None;
        self.map_initial_size = None;
        self.analysis_title = None;
        self.map_title = None;
        self.prefetch_checked = None;
        self.action_index = ActionIndex::default();
    }

    fn open_analysis(&mut self) {
        self.analysis_open = true;
        self.analysis_needs_show = true;
        self.analysis_initial_size = None;
        self.analysis_title = None;
        self.map_title = None;
        self.map_window_open = false;
        self.map_needs_show = false;
        self.map_cache = None;
        self.overlay_caches.clear();
        self.map_floor = 0;
        self.reset_map_view();
        self.battle = None;
        self.battle_time = 0.0;
        self.playing = false;
        self.last_tick = None;
        // Decoding every shard takes a moment; keep it off the UI thread.
        if let Some(index) = self.detail_index {
            let selected = self
                .rows
                .get(index)
                .filter(|row| !row.info.is_error())
                .map(|row| {
                    (
                        row.info.map_name.clone(),
                        row.info.folder_name.clone(),
                        row.folder.clone(),
                    )
                });
            if let Some((map_name, folder_name, folder)) = selected {
                self.analysis_map_name = Some(Arc::from(map_name.as_str()));
                self.analysis_folder_name = folder_name;
                // Start decoding the map right away; it runs on its own
                // worker thread in parallel with the battle snapshot decode
                // below instead of waiting for the first frame and blocking
                // the UI thread on PNG decoding.
                self.ensure_map_prefetch(&map_name);
                // Reuse the already decoded log when the same replay is
                // reopened; only switch back to Loading on a cache miss.
                if let Some((cached_folder, log)) = &self.battle_cache {
                    if cached_folder == &folder {
                        self.battle = Some(BattleState::Ready(log.clone()));
                        return;
                    }
                }
                self.battle = Some(BattleState::Loading);
                self.worker.submit(Job::BattleLog(folder));
            }
        }
    }

    fn close_analysis(&mut self) {
        self.analysis_open = false;
        self.analysis_needs_show = false;
        self.analysis_initial_size = None;
        self.analysis_title = None;
        self.map_window_open = false;
        self.map_needs_show = false;
        self.map_initial_size = None;
        self.map_title = None;
        self.map_cache = None;
        self.overlay_caches.clear();
        self.battle = None;
    }

    /// Opens or closes the optional standalone map viewport. The inline map in
    /// the analysis window always stays available; this is an alternative view
    /// (for example to move the map to another monitor).
    fn set_map_window_open(&mut self, open: bool) {
        self.map_window_open = open;
        self.map_needs_show = open;
        self.map_initial_size = None;
        self.map_title = None;
    }

    pub fn refresh(&mut self) {
        let Some(root) = self.root() else {
            let message = if self.config.root.trim().is_empty() {
                "请先选择录像根目录".to_string()
            } else {
                format!("目录不存在：{}", self.config.root.trim())
            };
            self.notify(LogLevel::Error, message);
            return;
        };
        self.rows.clear();
        self.shown.clear();
        self.shown_key = None;
        self.selected = None;
        self.players.clear();
        self.battle_cache = None;
        self.close_detail();
        if self.config.export_dir.trim().is_empty() {
            self.config.export_dir = root.join("replay_exports").display().to_string();
        }
        self.config.save();
        self.status.clear();
        self.push_log(LogLevel::Info, format!("开始解析 {}", root.display()));
        self.worker.submit(Job::Parse(root));
    }

    fn export(&mut self, only_selected: bool) {
        let items: Vec<ReplayInfo> = if only_selected {
            match self.selected_row() {
                Some(row) if !row.info.is_error() => vec![row.info.clone()],
                Some(_) => {
                    self.notify(LogLevel::Error, "该录像解析失败，无法导出");
                    return;
                }
                None => {
                    self.notify(LogLevel::Info, "请先选择一个录像");
                    return;
                }
            }
        } else {
            self.rows
                .iter()
                .filter(|row| !row.info.is_error())
                .map(|row| row.info.clone())
                .collect()
        };
        if items.is_empty() {
            self.notify(LogLevel::Info, "没有可导出的录像");
            return;
        }
        let Some(root) = self.root() else {
            self.notify(LogLevel::Error, "录像根目录无效");
            return;
        };
        let Some(out_dir) = self.export_dir() else {
            return;
        };
        let force = self.config.overwrite;
        let compression_level = self.config.compression_level;
        self.worker.submit(Job::Export {
            root,
            items,
            out_dir,
            force,
            compression_level,
        });
    }

    fn export_dir(&mut self) -> Option<PathBuf> {
        let configured = self.config.export_dir.trim().to_string();
        if !configured.is_empty() {
            let path = PathBuf::from(&configured);
            if path.is_dir() {
                return Some(path);
            }
            self.notify(LogLevel::Error, format!("导出目录不存在：{configured}"));
            return None;
        }
        self.pick_folder("选择导出目录")
    }

    fn pick_folder(&mut self, title: &str) -> Option<PathBuf> {
        let mut dialog = rfd::FileDialog::new().set_title(title);
        if let Some(root) = self.root() {
            dialog = dialog.set_directory(root);
        }
        let picked = dialog.pick_folder();
        if let Some(directory) = &picked {
            self.config.export_dir = directory.display().to_string();
            self.config.save();
        }
        picked
    }

    fn choose_root(&mut self) {
        let mut dialog = rfd::FileDialog::new().set_title("选择录像根目录");
        if let Some(root) = self.root() {
            dialog = dialog.set_directory(root);
        }
        if let Some(directory) = dialog.pick_folder() {
            self.config.root = directory.display().to_string();
            self.refresh();
        }
    }

    fn choose_export_dir(&mut self) {
        let mut dialog = rfd::FileDialog::new().set_title("选择导出目录");
        let configured = self.config.export_dir.trim().to_string();
        if !configured.is_empty() {
            dialog = dialog.set_directory(configured);
        } else if let Some(root) = self.root() {
            dialog = dialog.set_directory(root);
        }
        if let Some(directory) = dialog.pick_folder() {
            self.config.export_dir = directory.display().to_string();
            self.config.save();
        }
    }

    /// Loads (or reuses) the bundled overview picture for one map.
    fn resolve_map_texture(
        &mut self,
        context: &egui::Context,
        map_name: &str,
    ) -> Result<MapStatus, String> {
        let name = map_name.trim();
        let wanted = self.map_style;
        // Clamp the selected floor to the current map's floor list; switching
        // to a map with fewer floors falls back to 户外.
        if self.map_floor >= super::maps::floor_count(name) {
            self.map_floor = 0;
        }
        let wanted_floor = if wanted == MapStyle::Detail {
            self.map_floor
        } else {
            0
        };
        // Steady-state fast path: the active cache already matches, so reuse
        // its status without cloning the cache entry (and its key string).
        if let Some(cache) = self.map_cache.as_ref()
            && cache.key.0 == name
            && cache.key.1 == wanted
            && cache.key.2 == wanted_floor
        {
            return cache.status.clone();
        }
        // The key comparison borrows; only a miss allocates the String key.
        if let Some(position) = self.map_caches.iter().position(|cache| {
            cache.key.0 == name && cache.key.1 == wanted && cache.key.2 == wanted_floor
        }) {
            let cache = self.map_caches[position].clone();
            let status = cache.status.clone();
            // Move the hit to the front (LRU order).
            if position != 0 {
                let hit = self.map_caches.remove(position);
                self.map_caches.insert(0, hit);
            }
            self.map_cache = Some(cache);
            return status;
        }

        // A background prefetch for this exact picture is already running:
        // report "loading" instead of decoding synchronously on the UI thread.
        // The Msg::MapCache handler fills the cache and the next frame picks
        // the texture up from there.
        if self
            .prefetching
            .iter()
            .any(|(item, style, floor)| item == name && *style == wanted && *floor == wanted_floor)
        {
            self.map_cache = Some(MapCache {
                key: (name.to_string(), wanted, wanted_floor),
                texture: None,
                status: Err(MAP_LOADING_TEXT.to_string()),
                picture: None,
            });
            return Err(MAP_LOADING_TEXT.to_string());
        }
        let loaded = if name.is_empty() {
            Err("该录像没有地图信息".to_string())
        } else {
            super::maps::picture_selected(name, wanted, wanted_floor)
        };
        let key = (name.to_string(), wanted, wanted_floor);
        let cache = super::maps::load_map_cache(context, key, loaded);
        let status = cache.status.clone();
        self.map_cache = Some(cache.clone());
        self.store_map_cache(cache);
        status
    }

    /// Inserts one decoded map picture into the bounded LRU.
    fn store_map_cache(&mut self, cache: MapCache) {
        self.map_caches.retain(|entry| entry.key != cache.key);
        self.map_caches.insert(0, cache);
        // Keep a handful of recently shown maps/floors alive in VRAM so
        // flipping between them is instant without unbounded texture growth.
        if self.map_caches.len() > MAP_CACHE_LIMIT {
            self.map_caches.truncate(MAP_CACHE_LIMIT);
        }
    }

    /// Schedules background decoding/upload of every floor (and the radar
    /// picture) of `map_name` that is not cached or already in flight. Called
    /// when a detail view opens, so the analysis window and its floor tabs
    /// usually find ready textures instead of stalling the UI thread on PNG
    /// decoding.
    fn ensure_map_prefetch(&mut self, map_name: &str) {
        let name = map_name.trim();
        if name.is_empty() || self.prefetch_checked.as_deref() == Some(name) {
            return;
        }
        self.prefetch_checked = Some(name.to_string());
        let keys = super::maps::cache_keys(name);
        if keys.is_empty() {
            return;
        }
        let mut requests = Vec::new();
        for (style, floor) in keys {
            let known =
                self.map_caches.iter().any(|cache| {
                    cache.key.0 == name && cache.key.1 == style && cache.key.2 == floor
                }) || self
                    .prefetching
                    .iter()
                    .any(|(item, item_style, item_floor)| {
                        item == name && *item_style == style && *item_floor == floor
                    });
            if !known {
                requests.push((style, floor));
            }
        }
        if requests.is_empty() {
            return;
        }
        for &(style, floor) in &requests {
            self.prefetching.insert((name.to_string(), style, floor));
        }
        self.worker.submit(Job::MapPrefetch {
            map_name: name.to_string(),
            keys: requests,
        });
    }

    /// Whether a prefetched picture still belongs to the replay currently in
    /// the detail/analysis windows; late results for an abandoned map are
    /// dropped so they cannot evict the active map from the LRU.
    fn map_still_wanted(&self, key: &(String, MapStyle, usize)) -> bool {
        let name = key.0.as_str();
        let in_analysis = self.analysis_map_name.as_deref().map(str::trim) == Some(name);
        let in_detail = self
            .detail_index
            .and_then(|index| self.rows.get(index))
            .is_some_and(|row| row.info.map_name.trim() == name);
        in_analysis || in_detail
    }

    fn import(&mut self) {
        let Some(root) = self.root() else {
            self.notify(LogLevel::Error, "请先设置有效的录像根目录");
            return;
        };
        let picked = rfd::FileDialog::new()
            .set_title("选择要导入的 ZIP")
            .add_filter("ZIP 压缩包", &["zip"])
            .set_directory(&root)
            .pick_files();
        let Some(zips) = picked else {
            return;
        };
        if zips.is_empty() {
            return;
        }
        let force = self.config.overwrite;
        self.worker.submit(Job::Import { root, zips, force });
    }

    fn statistics(&mut self, json: bool) {
        let items: Vec<ReplayInfo> = self
            .rows
            .iter()
            .filter(|row| !row.info.is_error())
            .map(|row| row.info.clone())
            .collect();
        if items.is_empty() {
            self.notify(LogLevel::Info, "没有成功解析的录像");
            return;
        }
        let extension = if json { "json" } else { "csv" };
        let name = format!("replay_statistics.{extension}");
        let mut dialog = rfd::FileDialog::new()
            .set_title(if json {
                "保存统计数据 (JSON)"
            } else {
                "保存统计数据 (CSV)"
            })
            .set_file_name(&name)
            .add_filter(extension.to_uppercase(), &[extension]);
        if let Some(root) = self.root() {
            dialog = dialog.set_directory(root);
        }
        let Some(path) = dialog.save_file() else {
            return;
        };
        self.worker.submit(Job::Statistics { items, path, json });
    }

    fn consume(&mut self) {
        for message in self.worker.poll() {
            match message {
                Msg::Busy(label) => {
                    self.busy = label;
                }
                Msg::Parsed(entries) => {
                    let mut rows: Vec<Row> = entries
                        .into_iter()
                        .map(|(folder, info)| {
                            let hay = format!(
                                "{} {} {} {} {} {}",
                                info.folder_name,
                                info.mode_name,
                                info.map_name,
                                info.date_str,
                                info.time_str,
                                info.result_str
                            )
                            .to_lowercase();
                            Row {
                                date_key: date_key(&info),
                                info,
                                folder,
                                size: None,
                                hay,
                            }
                        })
                        .collect();
                    rows.sort_by_key(|row| row.info.is_error());
                    let ok = rows.iter().filter(|row| !row.info.is_error()).count();
                    let bad = rows.len() - ok;
                    self.rows = rows;
                    self.shown_key = None;
                    self.selected = None;
                    self.players.clear();
                    self.close_detail();
                    self.status = format!("找到 {} 个录像", self.rows.len());
                    if self.rows.is_empty() {
                        self.push_log(LogLevel::Info, "该目录下没有找到录像");
                    } else if bad > 0 {
                        self.push_log(
                            LogLevel::Warning,
                            format!("已解析 {ok} 个录像，{bad} 个无法解析"),
                        );
                    } else {
                        self.push_log(LogLevel::Success, format!("已解析 {ok} 个录像"));
                    }
                }
                Msg::Sizes(sizes) => {
                    let sizes: HashMap<PathBuf, u64> = sizes.into_iter().collect();
                    for row in &mut self.rows {
                        if let Some(size) = sizes.get(&row.folder) {
                            row.size = Some(*size);
                        }
                    }
                }
                Msg::Exported { ok, failures, dir } => {
                    let level = if failures.is_empty() {
                        LogLevel::Success
                    } else {
                        LogLevel::Error
                    };
                    let mut text = format!("已导出 {ok} 个 ZIP 到 {}", dir.display());
                    if let Some(first) = failures.first() {
                        text.push_str(&format!("；{} 个失败：{}", failures.len(), first));
                    }
                    self.notify(level, text);
                }
                Msg::Imported { ok, failures } => {
                    let level = if failures.is_empty() {
                        LogLevel::Success
                    } else {
                        LogLevel::Error
                    };
                    let mut text = format!("已导入 {ok} 个录像");
                    if let Some(first) = failures.first() {
                        text.push_str(&format!("；{} 个失败：{}", failures.len(), first));
                    }
                    self.notify(level, text);
                    if ok > 0 {
                        self.refresh();
                    }
                }
                Msg::Statistics(text) => self.notify(LogLevel::Success, text),
                Msg::Players(folder, players) => {
                    self.players
                        .insert(folder, PlayersState::Ready(Arc::new(players)));
                }
                Msg::PlayersFailed(folder, error) => {
                    self.players.insert(folder, PlayersState::Failed(error));
                }
                Msg::BattleLog(folder, log) => {
                    // Ignore a late answer for a replay the user already left.
                    let current = self.detail_index.and_then(|index| self.rows.get(index));
                    if current.is_some_and(|row| row.folder == folder) {
                        self.battle = Some(BattleState::Ready(log.clone()));
                    }
                    self.battle_cache = Some((folder, log));
                }
                Msg::BattleLogFailed(folder, error) => {
                    let current = self.detail_index.and_then(|index| self.rows.get(index));
                    if current.is_some_and(|row| row.folder == folder) {
                        self.battle = Some(BattleState::Failed(error));
                    }
                }
                Msg::MapCache(cache) => {
                    self.prefetching.remove(&cache.key);
                    if self.map_still_wanted(&cache.key)
                        && !self.map_caches.iter().any(|entry| entry.key == cache.key)
                    {
                        self.store_map_cache(cache);
                    }
                }
                Msg::Notice(text) => self.notify(LogLevel::Error, text),
            }
        }
    }

    fn rebuild_shown(&mut self) {
        // Compare the stored key field by field: building a fresh `RebuildKey`
        // would clone the query string on every frame just to find out that
        // nothing changed.
        if let Some(key) = &self.shown_key
            && key.query == self.query
            && key.filter == self.filter
            && key.sort == self.sort
            && key.sort_desc == self.sort_desc
            && key.only_errors == self.only_errors
            && key.rows_len == self.rows.len()
        {
            return;
        }
        let key = RebuildKey {
            query: self.query.clone(),
            filter: self.filter,
            sort: self.sort,
            sort_desc: self.sort_desc,
            only_errors: self.only_errors,
            rows_len: self.rows.len(),
        };
        let query = self.query.trim().to_lowercase();
        let high = self.filter == ResultFilter::High;
        let low = self.filter == ResultFilter::Low;
        let mut shown: Vec<usize> = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, row)| {
                if self.only_errors && !row.info.is_error() {
                    return false;
                }
                if !self.only_errors && row.info.is_error() && (high || low) {
                    return false;
                }
                if high && row.info.escape_count < 3 {
                    return false;
                }
                if low && row.info.escape_count >= 3 {
                    return false;
                }
                query.is_empty() || row.hay.contains(&query)
            })
            .map(|(index, _)| index)
            .collect();
        let rows = &self.rows;
        let sort = self.sort;
        let desc = self.sort_desc;
        shown.sort_by(|left, right| {
            let a = &rows[*left];
            let b = &rows[*right];
            let primary = a
                .info
                .is_error()
                .cmp(&b.info.is_error())
                .then_with(|| match sort {
                    SortKey::Folder => a.info.folder_name.cmp(&b.info.folder_name),
                    SortKey::Mode => a.info.mode_name.cmp(&b.info.mode_name),
                    SortKey::Map => a.info.map_name.cmp(&b.info.map_name),
                    SortKey::Escapes => a.info.escape_count.cmp(&b.info.escape_count),
                    SortKey::Date => a.date_key.cmp(&b.date_key),
                });
            if a.info.is_error() == b.info.is_error() && desc {
                primary.reverse()
            } else {
                primary
            }
        });
        self.shown = shown;
        self.shown_key = Some(key);
    }

    fn shortcuts(&mut self, context: &egui::Context) {
        if context.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
            if self.player_detail.is_some() {
                self.player_detail = None;
            } else if self.detail_index.is_some() {
                self.close_detail();
            }
        }
        if context.egui_wants_keyboard_input() {
            return;
        }
        let (refresh, export, export_all, search) = context.input_mut(|input| {
            (
                input.consume_key(egui::Modifiers::CTRL, egui::Key::R),
                input.consume_key(egui::Modifiers::CTRL, egui::Key::E),
                input.consume_key(egui::Modifiers::CTRL | egui::Modifiers::SHIFT, egui::Key::E),
                input.consume_key(egui::Modifiers::CTRL, egui::Key::F),
            )
        });
        if refresh && !self.is_busy() {
            self.refresh();
        }
        if export {
            self.export(true);
        }
        if export_all {
            self.export(false);
        }
        if search {
            context.memory_mut(|memory| memory.request_focus(Id::unique("search_box")));
        }
    }

    pub fn ui(&mut self, root_ui: &mut Ui) {
        let context = root_ui.ctx().clone();
        self.consume();
        self.rebuild_shown();
        self.shortcuts(&context);
        self.toolbar(root_ui);
        self.activity_panel(root_ui);
        self.list(root_ui);
        self.detail_window(&context);
        self.analysis_window(&context);
        self.map_window(&context);
        // Deferred child viewports repaint on their own schedule; wake the
        // open ones whenever root-side state changed (worker messages,
        // selection, window toggles) so they redraw with fresh data.
        if self.detail_open {
            context.request_repaint_of(detail_viewport_id());
        }
        if self.analysis_open {
            context.request_repaint_of(analysis_viewport_id());
        }
        if self.analysis_open && self.map_window_open {
            context.request_repaint_of(map_viewport_id());
        }
        if self.is_busy() {
            context.request_repaint_after(REPAINT_INTERVAL);
        }
    }

    /// Directory rows and action buttons, mirroring the Python GUI's top area.
    fn toolbar(&mut self, ui: &mut Ui) {
        egui::Panel::top("toolbar_panel").show(ui, |ui| {
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.label("录像根目录:");
                let response = ui.add(
                    TextEdit::singleline(&mut self.config.root)
                        .hint_text("例如 Documents\\video")
                        .desired_width(520.0),
                );
                if response.lost_focus() {
                    self.config.save();
                    if ui.input(|input| input.key_pressed(egui::Key::Enter)) && !self.is_busy() {
                        self.refresh();
                    }
                }
                if ui.button("浏览").clicked() {
                    self.choose_root();
                }
            });
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.label("导出路径:");
                let response = ui.add(
                    TextEdit::singleline(&mut self.config.export_dir)
                        .hint_text("ZIP 输出目录")
                        .desired_width(520.0),
                );
                if response.lost_focus() {
                    self.config.save();
                }
                if ui.button("浏览").clicked() {
                    self.choose_export_dir();
                }
                if ui
                    .checkbox(&mut self.config.overwrite, "覆盖已有文件")
                    .changed()
                {
                    self.config.save();
                }
                ui.label("压缩等级:");
                let mut level = self.config.compression_level;
                if ui
                    .add(
                        egui::Slider::new(
                            &mut level,
                            crate::zip::MIN_LEVEL..=crate::zip::MAX_LEVEL,
                        )
                        .text("0 最快–9 最小"),
                    )
                    .changed()
                {
                    self.config.compression_level = level;
                    self.config.save();
                }
            });
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(!self.is_busy(), Button::new("解析录像"))
                    .clicked()
                {
                    self.refresh();
                }
                if ui
                    .add_enabled(self.can_export_selected(), Button::new("导出为ZIP"))
                    .clicked()
                {
                    self.export(true);
                }
                if ui
                    .add_enabled(self.can_export_all(), Button::new("导出全部ZIP"))
                    .clicked()
                {
                    self.export(false);
                }
                let has_rows = self.can_export_all();
                ui.add_enabled_ui(has_rows, |ui| {
                    ui.menu_button("导出统计数据", |ui| {
                        if ui.button("导出 CSV").clicked() {
                            ui.close();
                            self.statistics(false);
                        }
                        if ui.button("导出 JSON").clicked() {
                            ui.close();
                            self.statistics(true);
                        }
                    });
                });
                if ui
                    .add_enabled(self.root().is_some(), Button::new("导入ZIP"))
                    .clicked()
                {
                    self.import();
                }
                ui.separator();
                if !self.status.is_empty() {
                    ui.label(self.status.as_str());
                }
            });
            ui.add_space(6.0);
        });
    }

    /// Resizable activity log, matching the style of minecraft-mod-downloader.
    fn activity_panel(&mut self, ui: &mut Ui) {
        egui::Panel::bottom("activity_panel")
            .resizable(true)
            .default_size(170.0)
            .show(ui, |ui| {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("活动日志").heading());
                    if ui.button("清空").clicked() {
                        self.logs.clear();
                    }
                });
                ui.separator();
                let logs = &self.logs;
                ScrollArea::vertical()
                    .id_salt("activity_log")
                    .stick_to_bottom(true)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if logs.is_empty() {
                            ui.weak("（暂无活动）");
                        }
                        for entry in logs {
                            ui.colored_label(entry.level.color(), entry.text.as_str());
                        }
                    });
            });
    }

    fn list(&mut self, ui: &mut Ui) {
        egui::CentralPanel::default().show(ui, |ui| {
            ui.add_space(4.0);
            self.list_header(ui);
            ui.separator();
            if self.rows.is_empty() {
                self.empty_state(ui);
                return;
            }
            if self.shown.is_empty() {
                ui.add_space(24.0);
                ui.vertical_centered(|ui| {
                    ui.weak("没有符合当前筛选条件的录像");
                });
                return;
            }
            // Group frames render one line plus 6 px on both sides and one
            // stroke edge. Keep the row pitch aligned to that exact frame
            // instead of laying out every off-screen row.
            let frame = egui::Frame::group(ui.style());
            let row_height = ui.spacing().interact_size.y + frame.total_margin().sum().y;
            let count = self.shown.len();
            ScrollArea::vertical()
                .id_salt("replay_rows")
                .auto_shrink([false, false])
                .show_rows(ui, row_height, count, |ui, range| {
                    for position in range {
                        if let Some(index) = self.shown.get(position).copied() {
                            self.replay_row(ui, index);
                        }
                    }
                });
        });
    }

    fn list_header(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("录像列表").heading());
            ui.label(RichText::new(format!("{} / {}", self.shown.len(), self.rows.len())).weak());
            ui.weak("双击查看详情");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add(
                    TextEdit::singleline(&mut self.query)
                        .id(Id::unique("search_box"))
                        .hint_text("搜索地图、模式、日期或哈希")
                        .desired_width(200.0),
                );
                let order_label = if self.sort_desc { "降序" } else { "升序" };
                if ui.button(order_label).clicked() {
                    self.sort_desc = !self.sort_desc;
                }
                ComboBox::from_id_salt("sort_box")
                    .selected_text(self.sort.label())
                    .width(96.0)
                    .show_ui(ui, |ui| {
                        for key in [
                            SortKey::Date,
                            SortKey::Escapes,
                            SortKey::Map,
                            SortKey::Mode,
                            SortKey::Folder,
                        ] {
                            ui.selectable_value(&mut self.sort, key, key.label());
                        }
                    });
                ComboBox::from_id_salt("filter_box")
                    .selected_text(self.filter.label())
                    .width(96.0)
                    .show_ui(ui, |ui| {
                        for filter in [ResultFilter::All, ResultFilter::High, ResultFilter::Low] {
                            ui.selectable_value(&mut self.filter, filter, filter.label());
                        }
                    });
                if self.rows.iter().any(|row| row.info.is_error()) {
                    ui.checkbox(&mut self.only_errors, "只看失败");
                }
            });
        });
    }

    fn replay_row(&mut self, ui: &mut Ui, index: usize) {
        let selected = self.selected == Some(index);
        let mut frame = egui::Frame::group(ui.style());
        if selected {
            frame = frame
                .fill(ui.visuals().selection.bg_fill)
                .stroke(ui.visuals().selection.stroke);
        }
        let inner = frame.show(ui, |ui| {
            // Reserve the scrollbar strip so right-aligned text is not clipped.
            let scroll_inset = ui.spacing().scroll.allocated_width();
            ui.set_width((ui.available_width() - scroll_inset).max(0.0));
            let row = &self.rows[index];
            let info = &row.info;
            ui.horizontal(|ui| {
                if info.is_error() {
                    ui.colored_label(COLOR_DANGER, RichText::new("解析失败").strong());
                    ui.label(RichText::new(info.folder_name.as_str()).weak());
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.add(
                            egui::Label::new(RichText::new(info.display_line.as_str()).weak())
                                .truncate(),
                        );
                    });
                    return;
                }
                ui.colored_label(
                    result_color(info.escape_count),
                    RichText::new(info.result_str.as_str()).strong(),
                );
                ui.label(RichText::new(info.map_name.as_str()).strong());
                ui.label(RichText::new(info.mode_name.as_str()).weak());
                ui.weak(format!("{}  {}", info.date_str, info.time_str));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let size_text = row
                        .size
                        .map(|size| format!("{:.1} MB", size as f64 / (1024.0 * 1024.0)))
                        .unwrap_or_else(|| "…".to_string());
                    ui.weak(size_text);
                    ui.weak(info.folder_name.as_str());
                });
            });
        });
        let response = ui.interact(
            inner.response.rect,
            inner.response.id.with(index),
            Sense::click(),
        );
        if response.clicked() {
            self.selected = Some(index);
        }
        if response.double_clicked() {
            self.open_detail(index);
        }
    }

    fn empty_state(&mut self, ui: &mut Ui) {
        ui.add_space(48.0);
        ui.vertical_centered(|ui| {
            ui.label(RichText::new("还没有解析结果").heading());
            ui.label("选择游戏录像目录（例如 Documents\\video），再点击「解析录像」。");
            ui.add_space(8.0);
            if self.root().is_none() && ui.button("选择录像目录").clicked() {
                self.choose_root();
            }
        });
    }

    /// Registers the detail window as a deferred viewport. It renders and
    /// repaints independently of the root window, so playback in the analysis
    /// window never forces this static page to redraw.
    fn detail_window(&mut self, context: &egui::Context) {
        if !self.detail_open {
            return;
        }
        let Some(index) = self.detail_index else {
            return;
        };
        let Some(row) = self.rows.get(index) else {
            self.close_detail();
            return;
        };
        let folder = row.folder.clone();
        let info = row.info.clone();
        // Decode the other floors while the user reads the detail page; by
        // the time the analysis window opens, switching floors is instant.
        self.ensure_map_prefetch(&info.map_name);
        let title = format!("录像详情 - {}", info.folder_name);
        let main_size = context.content_rect().size();
        let builder = egui::ViewportBuilder::default()
            .with_title(title)
            .with_inner_size(main_size)
            .with_min_inner_size([640.0, 480.0]);
        let Some(shared) = self.self_handle.upgrade() else {
            return;
        };
        context.show_viewport_deferred(detail_viewport_id(), builder, move |ui, _class| {
            lock_app(&shared).detail_viewport_ui(ui, index, &folder);
        });
    }

    /// Detail window body; runs in the deferred detail viewport's own pass.
    fn detail_viewport_ui(&mut self, ui: &mut Ui, index: usize, folder: &std::path::Path) {
        let context = ui.ctx().clone();
        // Never send `ViewportCommand::Close` from here: for an already closing
        // viewport the backend turns it back into a `Close` event on the next
        // pass, so the window would loop repainting forever without closing.
        // Clearing the state and waking the root is enough - the root pass
        // stops registering this deferred viewport, and egui/eframe drop the
        // native window with it.
        if context.input(|input| input.viewport().close_requested()) {
            self.close_detail();
            context.request_repaint_of(egui::ViewportId::ROOT);
            return;
        }
        if context.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
            if self.player_detail.is_some() {
                self.player_detail = None;
            } else {
                self.close_detail();
                context.request_repaint_of(egui::ViewportId::ROOT);
                return;
            }
        }
        let Some(info) = self.rows.get(index).map(|row| row.info.clone()) else {
            self.close_detail();
            context.request_repaint_of(egui::ViewportId::ROOT);
            return;
        };
        let players_state = self.players.get(folder).cloned();
        if players_state.is_none() {
            self.ensure_players(index);
        }

        let frame = egui::Frame::new()
            .fill(ui.visuals().panel_fill)
            .inner_margin(egui::Margin::same(12));
        frame.show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            if info.is_error() {
                ui.group(|ui| {
                    ui.colored_label(COLOR_DANGER, RichText::new("解析失败").strong());
                    ui.label(info.display_line.as_str());
                    ui.label(RichText::new(info.folder_name.as_str()).weak());
                });
            } else {
                ui.group(|ui| {
                    ui.label(RichText::new("对局信息").strong());
                    Grid::new("replay_info_grid")
                        .num_columns(4)
                        .spacing([16.0, 6.0])
                        .show(ui, |ui| {
                            ui.label("地图:");
                            ui.label(info.map_name.as_str());
                            ui.label("模式:");
                            ui.label(info.mode_name.as_str());
                            ui.end_row();

                            ui.label("日期:");
                            ui.label(info.date_str.as_str());
                            ui.label("时间:");
                            ui.label(info.time_str.as_str());
                            ui.end_row();

                            ui.label("结果:");
                            ui.label(info.result_str.as_str());
                            ui.label("逃生人数:");
                            ui.label(info.escape_count.to_string());
                            ui.end_row();
                        });
                });
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if !info.is_error() {
                    if ui.button("对局解析值（实验性）").clicked() {
                        self.open_analysis();
                        ui.ctx().request_repaint_of(egui::ViewportId::ROOT);
                    }
                }
                if ui.button("打开文件夹").clicked() {
                    let _ = std::process::Command::new("explorer").arg(folder).spawn();
                }
                if ui.button("复制哈希").clicked() {
                    ui.ctx().copy_text(info.folder_name.clone());
                }
            });
            if !info.is_error() {
                ui.add_space(6.0);
                ui.group(|ui| {
                    ui.label(RichText::new("玩家列表 (双击查看天赋)").strong());
                    match &players_state {
                        Some(PlayersState::Ready(players)) if players.is_empty() => {
                            ui.label("（无玩家数据）");
                        }
                        Some(PlayersState::Ready(players)) => {
                            let list_height = (ui.available_height() - 36.0).max(180.0);
                            ScrollArea::vertical()
                                .id_salt("replay_players")
                                .max_height(list_height)
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    for player in players.iter() {
                                        let role = if player.unit_type == 1 {
                                            "监管者"
                                        } else {
                                            "求生者"
                                        };
                                        let text = if player.unique_id.is_empty() {
                                            format!("{}   {}", player.player_name, role)
                                        } else {
                                            format!(
                                                "{}   {}   {}",
                                                player.player_name, role, player.unique_id
                                            )
                                        };
                                        if ui.selectable_label(false, text).double_clicked() {
                                            self.player_detail = Some(player.clone());
                                        }
                                    }
                                });
                        }
                        Some(PlayersState::Failed(error)) => {
                            ui.colored_label(COLOR_DANGER, error.as_str());
                        }
                        _ => {
                            ui.label("正在读取玩家数据…");
                        }
                    }
                });
            }
        });
        self.player_window(ui.ctx());
    }

    /// Per-frame inputs shared by the analysis and standalone map viewports:
    /// map name, its resolved status, uploaded texture and battle snapshot.
    fn viewport_content(
        &mut self,
        context: &egui::Context,
    ) -> (
        Arc<str>,
        Result<MapStatus, String>,
        Option<egui::TextureHandle>,
        Option<BattleState>,
    ) {
        let map_name = self
            .analysis_map_name
            .clone()
            .unwrap_or_else(|| Arc::from(""));
        self.ensure_map_prefetch(&map_name);
        // Resolve before entering the viewport closure: it borrows `self`, and
        // an overview PNG takes ~50 ms on first use (later hits the LRU cache).
        let map_status = self.resolve_map_texture(context, &map_name);
        let map_texture = self
            .map_cache
            .as_ref()
            .and_then(|cache| cache.texture.clone());
        let battle = self.battle.clone();
        (map_name, map_status, map_texture, battle)
    }

    /// Registers the analysis window as a deferred viewport. Its body runs and
    /// repaints in its own egui pass, so playback only redraws this window
    /// instead of forcing the root/main and detail windows to repaint too.
    fn analysis_window(&mut self, context: &egui::Context) {
        if !self.analysis_open {
            return;
        }
        let Some(index) = self.detail_index else {
            self.close_analysis();
            return;
        };
        if self.rows.get(index).is_none() {
            self.close_analysis();
            return;
        }
        let initial_size = *self.analysis_initial_size.get_or_insert_with(|| {
            let main_size = context.content_rect().size();
            egui::vec2(
                (main_size.x * 1.12).max(1180.0),
                (main_size.y * 1.05).max(760.0),
            )
        });
        let viewport_id = analysis_viewport_id();
        let folder_name = self.analysis_folder_name.as_str();
        let title = self
            .analysis_title
            .get_or_insert_with(|| format!("对局解析值（实验性） - {folder_name}"))
            .clone();
        let builder = egui::ViewportBuilder::default()
            .with_title(title)
            .with_inner_size(initial_size)
            .with_min_inner_size([960.0, 640.0])
            .with_resizable(true);
        let Some(shared) = self.self_handle.upgrade() else {
            return;
        };
        context.show_viewport_deferred(viewport_id, builder, move |ui, _class| {
            lock_app(&shared).analysis_viewport_ui(ui);
        });
        if self.analysis_needs_show {
            context.send_viewport_cmd_to(viewport_id, egui::ViewportCommand::Visible(true));
            self.analysis_needs_show = false;
        }
    }

    /// Analysis window body; runs in the deferred analysis viewport's pass.
    fn analysis_viewport_ui(&mut self, ui: &mut Ui) {
        let context = ui.ctx().clone();
        // See `detail_viewport_ui`: closing is driven by state plus a root
        // repaint; the root pass then stops registering this deferred viewport.
        if context.input(|input| input.viewport().close_requested()) {
            self.close_analysis();
            context.request_repaint_of(egui::ViewportId::ROOT);
            return;
        }
        if context.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
            self.close_analysis();
            context.request_repaint_of(egui::ViewportId::ROOT);
            return;
        }
        let Some(index) = self.detail_index else {
            self.close_analysis();
            context.request_repaint_of(egui::ViewportId::ROOT);
            return;
        };
        let Some(folder) = self.rows.get(index).map(|row| row.folder.clone()) else {
            self.close_analysis();
            context.request_repaint_of(egui::ViewportId::ROOT);
            return;
        };
        // Cloning the players state is an Arc bump now; folder/info are not
        // copied per frame, the stored analysis fields are used instead.
        let players_state = self.players.get(&folder).cloned();
        if players_state.is_none() {
            self.ensure_players(index);
        }
        let (map_name, map_status, map_texture, battle) = self.viewport_content(&context);

        // Left: map with the current position overlay and the time
        // scrubber. Right: players with their inferred positions.
        let frame = egui::Frame::new()
            .fill(ui.visuals().panel_fill)
            .inner_margin(egui::Margin::same(12));
        frame.show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            ui.horizontal_top(|ui| {
                let total_width = ui.available_width();
                let left_width = (total_width * 0.62).clamp(380.0, 1100.0);
                ui.allocate_ui_with_layout(
                    egui::vec2(left_width, ui.available_height()),
                    Layout::top_down(Align::Min),
                    |ui| {
                        self.map_panel(ui, &map_name, &map_status, &map_texture, &battle, true);
                    },
                );
                ui.separator();
                ui.allocate_ui_with_layout(
                    egui::vec2(ui.available_width(), ui.available_height()),
                    Layout::top_down(Align::Min),
                    |ui| {
                        ScrollArea::vertical()
                            .id_salt("analysis_players_pane")
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                self.players_panel(ui, &players_state, &battle);
                            });
                    },
                );
            });
        });
    }

    /// Registers the optional standalone map viewport as a deferred window.
    /// Opened from the map toolbar, closable without closing the analysis
    /// window; zoom and pan are shared with the inline map.
    fn map_window(&mut self, context: &egui::Context) {
        if !self.analysis_open || !self.map_window_open {
            return;
        }
        let Some(index) = self.detail_index else {
            self.set_map_window_open(false);
            return;
        };
        if self.rows.get(index).is_none() {
            self.set_map_window_open(false);
            return;
        }
        let map_name = self
            .analysis_map_name
            .clone()
            .unwrap_or_else(|| Arc::from(""));
        let initial_size = *self.map_initial_size.get_or_insert_with(|| {
            let main_size = context.content_rect().size();
            egui::vec2(
                (main_size.x * 1.08).max(960.0),
                (main_size.y * 1.02).max(700.0),
            )
        });
        let folder_name = self.analysis_folder_name.as_str();
        let title = self
            .map_title
            .get_or_insert_with(|| {
                let trimmed = map_name.trim();
                if trimmed.is_empty() {
                    format!("地图（独立窗口） - {folder_name}")
                } else {
                    format!("地图（独立窗口） - {folder_name} · {trimmed}")
                }
            })
            .clone();
        let viewport_id = map_viewport_id();
        let builder = egui::ViewportBuilder::default()
            .with_title(title)
            .with_inner_size(initial_size)
            .with_min_inner_size([640.0, 480.0])
            .with_resizable(true);
        let Some(shared) = self.self_handle.upgrade() else {
            return;
        };
        context.show_viewport_deferred(viewport_id, builder, move |ui, _class| {
            lock_app(&shared).map_viewport_ui(ui);
        });
        if self.map_needs_show {
            context.send_viewport_cmd_to(viewport_id, egui::ViewportCommand::Visible(true));
            self.map_needs_show = false;
        }
    }

    /// Standalone map body; runs in the deferred map viewport's pass.
    fn map_viewport_ui(&mut self, ui: &mut Ui) {
        let context = ui.ctx().clone();
        let close_requested = context.input(|input| input.viewport().close_requested())
            || context
                .input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        if close_requested {
            // Closing the optional map window leaves the analysis window with
            // its inline map untouched.
            self.set_map_window_open(false);
            context.request_repaint_of(egui::ViewportId::ROOT);
            return;
        }
        if !self.analysis_open || !self.map_window_open {
            // The root pass stops registering this viewport; no `Close`
            // command needed (see `detail_viewport_ui`).
            context.request_repaint_of(egui::ViewportId::ROOT);
            return;
        }
        let (map_name, map_status, map_texture, battle) = self.viewport_content(&context);
        let frame = egui::Frame::new()
            .fill(ui.visuals().panel_fill)
            .inner_margin(egui::Margin::same(10));
        frame.show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            self.map_panel(ui, &map_name, &map_status, &map_texture, &battle, false);
        });
    }

    /// Resets zoom/pan to the fitted whole-map view.
    fn reset_map_view(&mut self) {
        self.map_zoom = MAP_MIN_ZOOM;
        self.map_pan = egui::Vec2::ZERO;
    }

    /// Keeps the zoomed picture covering the viewport and pinned to the center
    /// in any axis where it is still narrower than the viewport.
    fn clamp_map_pan(&mut self, view_size: egui::Vec2, fit_size: egui::Vec2) {
        if self.map_zoom <= MAP_MIN_ZOOM {
            self.map_pan = egui::Vec2::ZERO;
            return;
        }
        let displayed = fit_size * self.map_zoom;
        let max_x = ((displayed.x - view_size.x) * 0.5).max(0.0);
        let max_y = ((displayed.y - view_size.y) * 0.5).max(0.0);
        self.map_pan.x = self.map_pan.x.clamp(-max_x, max_x);
        self.map_pan.y = self.map_pan.y.clamp(-max_y, max_y);
    }

    /// Zooms keeping the world point under `focus` fixed on screen.
    fn zoom_map_at(
        &mut self,
        factor: f32,
        focus: egui::Pos2,
        view_rect: egui::Rect,
        fit_size: egui::Vec2,
    ) {
        let old_zoom = self.map_zoom.clamp(MAP_MIN_ZOOM, MAP_MAX_ZOOM);
        let new_zoom = (old_zoom * factor).clamp(MAP_MIN_ZOOM, MAP_MAX_ZOOM);
        if (new_zoom - old_zoom).abs() < 1e-4 {
            return;
        }
        let old_size = fit_size * old_zoom;
        let new_size = fit_size * new_zoom;
        let old_min = view_rect.center() + self.map_pan - old_size * 0.5;
        let fraction_x = ((focus.x - old_min.x) / old_size.x.max(1e-3)).clamp(0.0, 1.0);
        let fraction_y = ((focus.y - old_min.y) / old_size.y.max(1e-3)).clamp(0.0, 1.0);
        // Keep the same image fraction under the focus point after scaling.
        let new_center = egui::pos2(
            focus.x - fraction_x * new_size.x + new_size.x * 0.5,
            focus.y - fraction_y * new_size.y + new_size.y * 0.5,
        );
        self.map_zoom = new_zoom;
        self.map_pan = new_center - view_rect.center();
        self.clamp_map_pan(view_rect.size(), fit_size);
    }

    /// Map panel used inline in the analysis window (`with_timeline = true`,
    /// battle scrubber below the map) and in the optional standalone viewport
    /// (`with_timeline = false`).
    fn map_panel(
        &mut self,
        ui: &mut Ui,
        map_name: &str,
        status: &Result<MapStatus, String>,
        texture: &Option<egui::TextureHandle>,
        battle: &Option<BattleState>,
        with_timeline: bool,
    ) {
        let old_style = self.map_style;
        let old_kind = self.analysis_image;
        let old_floor = self.map_floor;
        let zoom_before = (self.map_zoom, self.map_pan);
        let mut style = old_style;
        ui.horizontal(|ui| {
            ui.label(RichText::new("地图").strong());
            if !map_name.trim().is_empty() {
                ui.label(RichText::new(map_name).weak());
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let detach_label = if self.map_window_open {
                    "关闭独立窗口"
                } else {
                    "独立窗口"
                };
                if ui
                    .selectable_label(self.map_window_open, detach_label)
                    .on_hover_text("在单独的窗口中显示地图（备选视图；缩放/平移与内嵌地图共享）")
                    .clicked()
                {
                    let open = !self.map_window_open;
                    self.set_map_window_open(open);
                    ui.ctx().request_repaint_of(egui::ViewportId::ROOT);
                }
                ComboBox::from_id_salt("analysis_map_style")
                    .selected_text(style.label())
                    .show_ui(ui, |ui| {
                        for option in MapStyle::ALL {
                            ui.selectable_value(&mut style, option, option.label());
                        }
                    });
            });
        });
        if style != old_style {
            self.map_style = style;
            // Detail and radar drawings have different aspect ratios; start
            // from the fitted view again when switching rendering.
            self.reset_map_view();
            if self.map_window_open {
                ui.ctx().request_repaint_of(map_viewport_id());
            }
        }

        // Special analysis pictures: live overlay or full-match charts.
        let mut export_requested = false;
        ui.horizontal(|ui| {
            ui.label(RichText::new("分析图").strong());
            for kind in AnalysisImageKind::ALL {
                ui.selectable_value(&mut self.analysis_image, kind, kind.label());
            }
            if self.analysis_image != old_kind && self.map_window_open {
                ui.ctx().request_repaint_of(map_viewport_id());
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .button("导出图片")
                    .on_hover_text("把当前分析图导出为 PNG 图片")
                    .clicked()
                {
                    export_requested = true;
                }
            });
        });

        let floor_options = super::maps::floors(map_name);
        let mut zoom_request: Option<f32> = None;
        let mut reset_requested = false;
        ui.horizontal(|ui| {
            if floor_options.len() > 1 && matches!(status, Ok(s) if s.style == MapStyle::Detail) {
                ui.label(RichText::new("楼层").strong());
                let mut selected = self.map_floor.min(floor_options.len() - 1);
                for (index, option) in floor_options.iter().enumerate() {
                    ui.selectable_value(&mut selected, index, option.label);
                }
                self.map_floor = selected;
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .small_button("适应")
                    .on_hover_text("恢复 100% 并居中（也可双击地图）")
                    .clicked()
                {
                    reset_requested = true;
                }
                if ui
                    .small_button("+")
                    .on_hover_text("放大（滚轮向上 / Ctrl+滚轮）")
                    .clicked()
                {
                    zoom_request = Some(1.25);
                }
                let percent = (self.map_zoom * 100.0).round() as i32;
                if percent != self.zoom_percent {
                    self.zoom_percent = percent;
                    self.zoom_label = format!("{percent}%");
                }
                ui.label(self.zoom_label.as_str());
                if ui
                    .small_button("−")
                    .on_hover_text("缩小（滚轮向下 / Ctrl+滚轮）")
                    .clicked()
                {
                    zoom_request = Some(0.8);
                }
            });
        });
        ui.add_space(6.0);

        let log_arc = match battle {
            Some(BattleState::Ready(log)) => Some(log),
            _ => None,
        };
        let log = log_arc.map(|log| log.as_ref());
        let duration = log.map(|log| log.duration).unwrap_or(0.0);
        let current = log
            .map(|log| log.clamp_time(self.battle_time))
            .unwrap_or(0.0);
        if export_requested {
            self.export_analysis_image(status, battle, current);
            ui.ctx().request_repaint_of(egui::ViewportId::ROOT);
        }
        if self.map_floor != old_floor && self.map_window_open {
            ui.ctx().request_repaint_of(map_viewport_id());
        }

        match (status, texture) {
            (Ok(status), Some(texture)) => {
                let tex_size = texture.resolution_vec2();
                let max_width = ui.available_width().max(120.0);
                // Inline: leave room for the transport row, scrubber and
                // alignment controls below the picture. Standalone: only the
                // one-line footer.
                let reserved_height = if with_timeline { 230.0 } else { 34.0 };
                let max_height = (ui.available_height() - reserved_height).max(120.0);
                let scale = (max_width / tex_size.x).min(max_height / tex_size.y);
                let canvas_size = (tex_size * scale).max(egui::vec2(120.0, 120.0));
                let (view_rect, response) =
                    ui.allocate_exact_size(canvas_size, Sense::click_and_drag());
                // At 100% the picture fills the allocated canvas exactly; the
                // zoomed picture is clipped to the same rectangle.
                let fit_size = view_rect.size();

                // Wheel / ctrl-wheel / pinch zoom around the hovered point.
                if response.hovered() {
                    let (scroll, zoom_delta) =
                        ui.input(|input| (input.smooth_scroll_delta.y, input.zoom_delta()));
                    let factor = if (zoom_delta - 1.0).abs() > 1e-4 {
                        zoom_delta
                    } else if scroll.abs() > 1e-4 {
                        (scroll * 0.0018).exp()
                    } else {
                        1.0
                    };
                    if (factor - 1.0).abs() > 1e-5 {
                        let focus = response.hover_pos().unwrap_or(view_rect.center());
                        self.zoom_map_at(factor, focus, view_rect, fit_size);
                    }
                }
                if let Some(factor) = zoom_request {
                    self.zoom_map_at(factor, view_rect.center(), view_rect, fit_size);
                }
                if reset_requested || response.double_clicked() {
                    self.reset_map_view();
                }
                if response.dragged() {
                    self.map_pan += response.drag_delta();
                    self.clamp_map_pan(view_rect.size(), fit_size);
                }
                if self.map_zoom != zoom_before.0 || self.map_pan != zoom_before.1 {
                    if with_timeline && self.map_window_open {
                        ui.ctx().request_repaint_of(map_viewport_id());
                    } else if !with_timeline {
                        ui.ctx().request_repaint_of(analysis_viewport_id());
                    }
                }

                let displayed = fit_size * self.map_zoom;
                let image_rect =
                    egui::Rect::from_center_size(view_rect.center() + self.map_pan, displayed);
                if self.map_zoom > MAP_MIN_ZOOM {
                    if response.dragged() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                    } else if response.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
                    }
                }
                let bg = ui.visuals().extreme_bg_color;
                let painter = ui.painter_at(view_rect);
                painter.rect_filled(view_rect, 4.0, bg);
                painter.image(
                    texture.id(),
                    image_rect,
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    Color32::WHITE,
                );
                match self.analysis_image {
                    AnalysisImageKind::Live => {
                        self.paint_positions(
                            &painter, image_rect, log, current, &response, view_rect,
                        );
                    }
                    kind => {
                        let overlay_bounds = log.and_then(|log| self.map_bounds(log));
                        let visible = image_rect.intersect(view_rect);
                        if visible.is_positive()
                            && let (Some(log_arc), Some(bounds)) = (log_arc, overlay_bounds)
                        {
                            let map_w = status.size[0].max(1) as f32;
                            let map_h = status.size[1].max(1) as f32;
                            // Visible rectangle in map-picture pixels.
                            let px_per_point_x = map_w / image_rect.width().max(1.0);
                            let px_per_point_y = map_h / image_rect.height().max(1.0);
                            let x0 = ((visible.min.x - image_rect.min.x) * px_per_point_x)
                                .clamp(0.0, map_w);
                            let y0 = ((visible.min.y - image_rect.min.y) * px_per_point_y)
                                .clamp(0.0, map_h);
                            let source_w =
                                (visible.width() * px_per_point_x).min(map_w - x0).max(0.0);
                            let source_h =
                                (visible.height() * px_per_point_y).min(map_h - y0).max(0.0);
                            let pixels_per_point = ui.ctx().pixels_per_point();
                            let output = [
                                ((visible.width() * pixels_per_point).ceil() as usize)
                                    .clamp(1, 8192),
                                ((visible.height() * pixels_per_point).ceil() as usize)
                                    .clamp(1, 8192),
                            ];
                            let crop = super::analysis_image::OverlayCrop {
                                source: [x0, y0, source_w, source_h],
                                output,
                            };
                            let surface = u8::from(!with_timeline);
                            if let Some(overlay) = self.ensure_overlay_texture(
                                ui.ctx(),
                                log_arc,
                                surface,
                                kind,
                                bounds,
                                status.size,
                                crop,
                                current,
                            ) {
                                // The texture contains exactly this crop, so it is
                                // drawn full-UV onto the visible rectangle (not as a
                                // sub-UV of the whole map rect, which would stretch
                                // a fraction of the crop across the whole map).
                                painter.image(
                                    overlay.id(),
                                    visible,
                                    egui::Rect::from_min_max(
                                        egui::pos2(0.0, 0.0),
                                        egui::pos2(1.0, 1.0),
                                    ),
                                    Color32::WHITE,
                                );
                            }
                        }
                    }
                }

                ui.add_space(4.0);
                let kind_hint = if self.analysis_image == AnalysisImageKind::Live {
                    "滚轮缩放 / 拖动平移 / 双击复位"
                } else {
                    "颜色对应右侧玩家列表 · 滚轮缩放 / 拖动平移"
                };
                let kind_flag = self.analysis_image != AnalysisImageKind::Live;
                let same_footer = self.map_footer_key.as_ref().is_some_and(|key| {
                    key.0 == map_name
                        && key.1 == status.style
                        && key.2 == self.map_floor
                        && key.3 == kind_flag
                });
                if !same_footer {
                    let floor_label = status
                        .floor_label
                        .map(|label| format!(" · {label}"))
                        .unwrap_or_default();
                    self.map_footer_text = format!(
                        "{}×{} 像素（内置资源 · {}{}） · {}",
                        status.size[0],
                        status.size[1],
                        status.style.label(),
                        floor_label,
                        kind_hint
                    );
                    self.map_footer_key = Some((
                        map_name.to_string(),
                        status.style,
                        self.map_floor,
                        kind_flag,
                    ));
                }
                ui.weak(self.map_footer_text.as_str());
            }
            (Ok(_), None) => {
                ui.colored_label(COLOR_WARNING, "地图图片尚未上传到显存");
            }
            (Err(error), _) if error == MAP_LOADING_TEXT => {
                ui.weak(error.as_str());
            }
            (Err(error), _) => {
                ui.colored_label(COLOR_WARNING, error.as_str());
            }
        }

        if with_timeline {
            ui.add_space(8.0);
            self.timeline(ui, log, duration, current);
        }
    }

    /// Draws the inferred player positions on top of the (possibly zoomed)
    /// map picture. `image_rect` is the on-screen rectangle of the whole
    /// picture; the painter is already clipped to the map viewport.
    fn paint_positions(
        &self,
        painter: &egui::Painter,
        image_rect: egui::Rect,
        log: Option<&crate::battle_log::BattleLog>,
        current: f64,
        response: &egui::Response,
        view_rect: egui::Rect,
    ) {
        let Some(log) = log else {
            return;
        };
        let Some(bounds) = self.map_bounds(log) else {
            return;
        };
        let projection = Projection::new(
            bounds,
            self.rotation,
            self.mirror_x,
            self.fit,
            image_rect.width(),
            image_rect.height(),
        );
        for (player, color) in players_with_colors(log) {
            if player.samples.is_empty() {
                continue;
            }
            // Short ghost trail: only the samples inside the last few seconds,
            // ending at the sample in effect now. Both bounds come from the
            // same binary searches `sample_at` would perform, so the current
            // sample does not need a second lookup.
            const WINDOW: f64 = 8.0;
            let end = player.samples.partition_point(|sample| sample.t <= current);
            let start = player
                .samples
                .partition_point(|sample| sample.t < current - WINDOW);
            if end > start + 1 {
                let mut trail = Vec::with_capacity(end - start);
                for sample in &player.samples[start..end] {
                    let (u, v) = projection.project(sample.x, sample.z);
                    trail.push(image_rect.min + egui::vec2(u, v));
                }
                painter.add(egui::Shape::line(
                    trail,
                    egui::Stroke::new(1.5, color.gamma_multiply(0.45)),
                ));
            }
            let sample = player.samples[if end == 0 { 0 } else { end - 1 }];
            let (u, v) = projection.project(sample.x, sample.z);
            let centre = image_rect.min + egui::vec2(u, v);
            painter.circle_filled(centre, 6.0, color);
            painter.circle_stroke(centre, 7.0, egui::Stroke::new(1.0, Color32::BLACK));
            if let Some(heading) = sample.heading {
                let radians = projection.heading_to_screen(heading).to_radians();
                let dir = egui::vec2(radians.cos(), radians.sin());
                painter.line_segment([centre, centre + dir * 13.0], egui::Stroke::new(2.0, color));
            }
        }
        if let Some(hover) = response.hover_pos() {
            if view_rect.contains(hover) && image_rect.contains(hover) {
                let local = hover - image_rect.min;
                let (world_x, world_z) = projection
                    .unproject(local.x / image_rect.width(), local.y / image_rect.height());
                response
                    .clone()
                    .on_hover_text(format!("世界坐标 x={world_x:.0}  z={world_z:.0}"));
            }
        }
    }

    /// World frame used for the picture: the map's fixed frame when known,
    /// otherwise the match footprint as a fallback.
    fn map_bounds(&self, log: &crate::battle_log::BattleLog) -> Option<(f64, f64, f64, f64)> {
        // The resolved cache already carries the world rectangle of the
        // picture, so no per-frame map lookup is needed.
        let frame = self
            .map_cache
            .as_ref()
            .and_then(|cache| cache.status.as_ref().ok().map(|status| status.world));
        frame.or(log.bounds)
    }

    /// Returns the cached overlay texture for a special analysis picture,
    /// rasterizing and uploading it once per battle log / map / view state.
    #[allow(clippy::too_many_arguments)]
    fn ensure_overlay_texture(
        &mut self,
        context: &egui::Context,
        log: &Arc<crate::battle_log::BattleLog>,
        surface: u8,
        kind: AnalysisImageKind,
        bounds: (f64, f64, f64, f64),
        map_size: [usize; 2],
        crop: super::analysis_image::OverlayCrop,
        current: f64,
    ) -> Option<egui::TextureHandle> {
        if kind == AnalysisImageKind::Live {
            return None;
        }
        let bounds_bits = [
            bounds.0.to_bits(),
            bounds.1.to_bits(),
            bounds.2.to_bits(),
            bounds.3.to_bits(),
        ];
        let rotation = self.rotation;
        let mirror_x = self.mirror_x;
        let fit = self.fit;
        let same_view = |cache: &OverlayCache, map_key: &(String, MapStyle, usize)| {
            cache.map_key == *map_key
                && cache.surface == surface
                && Arc::ptr_eq(&cache.log, log)
                && cache.bounds_bits == bounds_bits
                && cache.rotation == rotation
                && cache.mirror_x == mirror_x
                && cache.fit == fit
                && cache.map_size == map_size
                && cache.crop == crop
        };
        // Steady-state path: compare against the active map key in place
        // instead of cloning the key string on every repaint.
        if let Some(map_key) = self.map_cache.as_ref().map(|cache| &cache.key) {
            if let Some(cache) = self
                .overlay_caches
                .iter()
                .find(|cache| cache.kind == kind && same_view(cache, map_key))
            {
                return Some(cache.texture.clone());
            }
        }
        let map_key = self.map_cache.as_ref()?.key.clone();
        let pixels = super::analysis_image::render_overlay_view(
            log.as_ref(),
            bounds,
            rotation,
            mirror_x,
            fit,
            map_size,
            crop,
            kind,
            current,
        );
        let image = egui::ColorImage::new(crop.output, pixels);
        let texture = context.load_texture(
            format!(
                "idv_analysis_image:{}:{:?}:{:?}:{kind:?}",
                map_key.0, map_key.1, map_key.2
            ),
            image,
            egui::TextureOptions::LINEAR,
        );
        // Keep the other modes of the same map/log/view cached so flipping
        // between 走线图 / 散点图 / 热力图 is instant; stale views are dropped.
        self.overlay_caches
            .retain(|cache| same_view(cache, &map_key));
        self.overlay_caches.insert(
            0,
            OverlayCache {
                log: log.clone(),
                map_key,
                kind,
                bounds_bits,
                rotation,
                mirror_x,
                fit,
                surface,
                map_size,
                crop,
                texture: texture.clone(),
            },
        );
        Some(texture)
    }

    /// Saves the selected analysis picture (map + overlay) as a PNG file.
    fn export_analysis_image(
        &mut self,
        status: &Result<MapStatus, String>,
        battle: &Option<BattleState>,
        current: f64,
    ) {
        if status.is_err() {
            self.notify(LogLevel::Error, "当前地图不可用，无法导出分析图片");
            return;
        }
        let Some(log) = (match battle {
            Some(BattleState::Ready(log)) => Some(log.clone()),
            _ => None,
        }) else {
            self.notify(
                LogLevel::Warning,
                "战斗数据尚未解析完成，暂时无法导出分析图片",
            );
            return;
        };
        let Some(map_key) = self.map_cache.as_ref().map(|cache| cache.key.clone()) else {
            self.notify(LogLevel::Warning, "地图图片尚未加载，无法导出分析图片");
            return;
        };
        let (key_name, key_style, key_floor) = map_key;
        // Reuse the pixels already decoded for the on-screen texture; only
        // fall back to decoding the bundled PNG if they are not cached.
        let picture = match self
            .map_cache
            .as_ref()
            .and_then(|cache| cache.picture.clone())
        {
            Some(picture) => picture,
            None => match super::maps::picture_selected(&key_name, key_style, key_floor) {
                Ok(picture) => Arc::new(picture),
                Err(error) => {
                    self.notify(LogLevel::Error, format!("读取地图图片失败：{error}"));
                    return;
                }
            },
        };
        let kind = self.analysis_image;
        let folder_name = self.analysis_folder_name.clone();
        let suggested = format!(
            "{}_{}_{}.png",
            crate::text::sanitize_file_name(&folder_name),
            crate::text::sanitize_file_name(key_name.trim()),
            crate::text::sanitize_file_name(kind.label()),
        );
        let mut dialog = rfd::FileDialog::new()
            .set_title("导出分析图片")
            .add_filter("PNG 图片", &["png"])
            .set_file_name(&suggested);
        if let Some(index) = self.detail_index {
            if let Some(row) = self.rows.get(index) {
                dialog = dialog.set_directory(&row.folder);
            }
        }
        let Some(path) = dialog.save_file() else {
            return;
        };
        let bounds = self.map_bounds(log.as_ref()).unwrap_or(picture.world);
        let (width, height) = (picture.size[0], picture.size[1]);
        let overlay = super::analysis_image::render_overlay(
            log.as_ref(),
            bounds,
            self.rotation,
            self.mirror_x,
            self.fit,
            width,
            height,
            kind,
            current,
        );
        let rgba = super::analysis_image::composite_on_map(&picture.rgba, &overlay);
        match super::analysis_image::encode_png_rgba(width, height, &rgba) {
            Ok(bytes) => match std::fs::write(&path, bytes) {
                Ok(()) => self.notify(
                    LogLevel::Success,
                    format!("已导出{}：{}", kind.label(), path.display()),
                ),
                Err(error) => {
                    self.notify(LogLevel::Error, format!("写入图片失败：{error}"));
                }
            },
            Err(error) => self.notify(LogLevel::Error, error),
        }
    }

    /// Battle-time ruler: ticks and labels every 30 s (60 s on long matches)
    /// so the scrubber reads like a timeline instead of a bare slider. Tick
    /// labels are preformatted once per battle log by [`ActionIndex`].
    fn time_ruler(ui: &mut Ui, ticks: &[(f64, String)], start: f64, end: f64) {
        let span = (end - start).max(0.1);
        let width = ui.available_width().max(240.0);
        let height = 18.0;
        let (rect, _) = ui.allocate_exact_size(egui::vec2(width, height), Sense::hover());
        let painter = ui.painter_at(rect);
        let line = egui::Stroke::new(1.0, ui.visuals().weak_text_color());
        let text_color = ui.visuals().weak_text_color();
        for (t, label) in ticks {
            let x = rect.min.x + ((*t - start) / span) as f32 * rect.width();
            painter.line_segment(
                [egui::pos2(x, rect.max.y - 6.0), egui::pos2(x, rect.max.y)],
                line,
            );
            painter.text(
                egui::pos2(x, rect.min.y),
                egui::Align2::CENTER_TOP,
                label.as_str(),
                egui::FontId::proportional(10.0),
                text_color,
            );
        }
    }

    /// Battle-time scrubber, playback and the replay's own markers.
    fn timeline(
        &mut self,
        ui: &mut Ui,
        log: Option<&crate::battle_log::BattleLog>,
        duration: f64,
        current: f64,
    ) {
        let Some(log) = log else {
            match &self.battle {
                Some(BattleState::Failed(error)) => {
                    ui.colored_label(COLOR_DANGER, error.as_str());
                }
                _ => {
                    ui.label("正在解析战斗快照…");
                }
            }
            return;
        };
        // Cached per battle log so the timeline does not rebuild static
        // summary strings on every repaint during playback.
        if let Some(BattleState::Ready(log_arc)) = &self.battle {
            self.action_index.ensure(log_arc);
        }
        let start = log.first_time();
        let time_before = self.battle_time;

        // Playback advances the selected time at a real-time rate.
        if self.playing {
            let now = std::time::Instant::now();
            let delta = self
                .last_tick
                .map(|last| now.duration_since(last).as_secs_f64())
                .unwrap_or(0.0);
            self.last_tick = Some(now);
            self.battle_time += delta;
            if self.battle_time >= duration {
                self.battle_time = duration;
                self.playing = false;
            }
            // egui subtracts the predicted frame time from a requested delay,
            // so a plain 16 ms request still lands on the next 120 Hz frame.
            // Adding `predicted_dt` back keeps the intended ~60 FPS cadence.
            let predicted = Duration::try_from_secs_f32(ui.ctx().input(|input| input.predicted_dt))
                .unwrap_or(Duration::ZERO);
            ui.ctx()
                .request_repaint_after(PLAYBACK_REPAINT.saturating_add(predicted));
        } else {
            self.last_tick = None;
        }

        // The clock text only changes once per displayed second.
        let rounded = current.max(0.0).round() as i64;
        if rounded != self.clock_key {
            self.clock_key = rounded;
            self.clock_text.clear();
            crate::battle_log::BattleLog::push_time(&mut self.clock_text, current);
        }

        // Transport row: play/pause, jump to start/end, and the clock.
        ui.horizontal(|ui| {
            let label = if self.playing { "暂停" } else { "播放" };
            if ui.button(label).clicked() {
                if !self.playing && self.battle_time >= duration {
                    self.battle_time = start;
                }
                self.playing = !self.playing;
            }
            if ui.button("起点").clicked() {
                self.battle_time = start;
                self.playing = false;
            }
            if ui.button("终点").clicked() {
                self.battle_time = duration;
                self.playing = false;
            }
            ui.label(RichText::new(self.clock_text.as_str()).monospace());
            ui.weak("/");
            ui.weak(self.action_index.duration_text.as_str());
        });

        if duration <= start {
            ui.colored_label(COLOR_WARNING, "录像没有可用的时间数据");
            return;
        }

        // Ruler with a tick every 30 s (or every 60 s on long matches), then a
        // full-width slider so a ten-minute match still gives fine control.
        Self::time_ruler(ui, &self.action_index.ruler_ticks, start, duration);
        ui.spacing_mut().slider_width = ui.available_width().max(240.0);
        let mut time = current;
        if ui
            .add(
                egui::Slider::new(&mut time, start..=duration)
                    .show_value(false)
                    .trailing_fill(true),
            )
            .changed()
        {
            self.battle_time = time;
            self.playing = false;
        }
        // Second-level nudge buttons for precise positioning.
        ui.horizontal(|ui| {
            for (label, step) in [
                ("−60s", -60.0),
                ("−10s", -10.0),
                ("−1s", -1.0),
                ("+1s", 1.0),
                ("+10s", 10.0),
                ("+60s", 60.0),
            ] {
                if ui.small_button(label).clicked() {
                    self.battle_time = (self.battle_time + step).clamp(start, duration);
                    self.playing = false;
                }
            }
            ui.weak("拖动滑块或微调");
        });

        // Marker buttons are preformatted once per battle log.
        if !self.action_index.marker_rows.is_empty() {
            ui.horizontal_wrapped(|ui| {
                ui.weak("事件:");
                for (marker_t, text) in &self.action_index.marker_rows {
                    if ui.small_button(text.as_str()).clicked() {
                        self.battle_time = log.clamp_time(*marker_t);
                        self.playing = false;
                    }
                }
            });
        }

        ui.weak(self.action_index.shard_summary.as_str());
        if let Some(missing) = self.action_index.missing_text.as_deref() {
            ui.colored_label(COLOR_WARNING, missing);
        }

        // Picture alignment controls: the world frame and orientation are
        // fixed per map by the radar config; these are optional overrides.
        let view_before = (self.rotation, self.mirror_x, self.fit);
        ui.horizontal_wrapped(|ui| {
            ui.label("对齐:");
            ComboBox::from_id_salt("analysis_rotation")
                .selected_text(self.rotation.label())
                .show_ui(ui, |ui| {
                    for option in Rotation::ALL {
                        ui.selectable_value(&mut self.rotation, option, option.label());
                    }
                });
            ui.checkbox(&mut self.mirror_x, "镜像");
            ComboBox::from_id_salt("analysis_fit")
                .selected_text(self.fit.label())
                .show_ui(ui, |ui| {
                    for option in FitMode::ALL {
                        ui.selectable_value(&mut self.fit, option, option.label());
                    }
                });
        });
        let bounds = self.map_bounds(log).unwrap_or((0.0, 0.0, 0.0, 0.0));
        let world_text = self.action_index.world_text(bounds);
        ui.weak(world_text);
        if self.map_window_open
            && (self.battle_time != time_before
                || view_before != (self.rotation, self.mirror_x, self.fit))
        {
            ui.ctx().request_repaint_of(map_viewport_id());
        }
    }

    /// Right pane: every player as a collapsible dropdown. Expanding a player
    /// shows their position at the selected time plus nested dropdowns of the
    /// raw behavior events extracted from the replay.
    fn players_panel(
        &mut self,
        ui: &mut Ui,
        state: &Option<PlayersState>,
        battle: &Option<BattleState>,
    ) {
        ui.label(RichText::new("玩家信息").strong());
        ui.weak("点击玩家 / 行为类型展开或收起");
        ui.weak("行为按事件中出现的玩家 uid 归属；不含 uid 的事件列在最下方");
        ui.horizontal(|ui| {
            ui.weak("行为行显示：");
            ui.selectable_value(&mut self.action_wrap, true, "自动换行")
                .on_hover_text("长事件跨多行完整显示");
            ui.selectable_value(&mut self.action_wrap, false, "不换行")
                .on_hover_text("单行显示，超出部分省略，悬停查看完整内容");
        });
        ui.add_space(6.0);
        let wrap = self.action_wrap;
        let (log_arc, log) = match battle {
            Some(BattleState::Ready(log)) => (Some(log), Some(log.as_ref())),
            _ => (None, None),
        };
        if let Some(log_arc) = log_arc {
            // Rebuilds only when a different battle log is shown.
            self.action_index.ensure(log_arc);
        }
        let current = log
            .map(|log| log.clamp_time(self.battle_time))
            .unwrap_or(0.0);
        let tracks = log.map(|log| log.players.as_slice()).unwrap_or(&[]);
        let actions = log.map(|log| log.actions.as_slice()).unwrap_or(&[]);
        // Borrow the shared player list instead of cloning every name/id into
        // fresh Strings on each repaint.
        let players: &[PlayerGeniusInfo] = match state {
            Some(PlayersState::Ready(players)) => players.as_slice(),
            _ => &[],
        };
        if tracks.is_empty() && players.is_empty() {
            match state {
                Some(PlayersState::Failed(error)) => {
                    ui.colored_label(COLOR_DANGER, error.as_str());
                }
                _ => {
                    ui.label("正在读取玩家数据…");
                }
            }
            return;
        }
        let mut survivor_index = 0usize;
        for player in tracks {
            let color = next_player_color(player.unit_type, &mut survivor_index);
            let player_uid = player.uid;
            let group = self.action_index.group(player_uid);
            let action_count = group.map(|group| group.total).unwrap_or(0);
            let header = group.map(|group| group.header.as_str()).unwrap_or("");
            egui::CollapsingHeader::new(RichText::new(header).color(color).strong())
                .id_salt(("analysis_player", player_uid))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.colored_label(color, "●");
                        ui.weak(role_label(player.unit_type));
                        ui.weak(format!("uid: {}", player.uid));
                        if !player.unique_id.is_empty() {
                            ui.weak(format!("ID: {}", player.unique_id));
                        }
                    });
                    match player.sample_at(current) {
                        Some(sample) => {
                            ui.label(format!(
                                "推断位置 x={:.0} z={:.0}（{} 采样）",
                                sample.x,
                                sample.z,
                                player.samples.len()
                            ));
                            if let Some(bounds) = log.and_then(|log| log.bounds) {
                                let (fx, fz) = relative_position(bounds, sample.x, sample.z);
                                ui.weak(format!(
                                    "相对地图：左右 {:.0}% 上下 {:.0}%",
                                    fx * 100.0,
                                    fz * 100.0
                                ));
                            }
                        }
                        None => {
                            ui.weak("该时刻没有位置采样");
                        }
                    }
                    ui.add_space(4.0);
                    if action_count == 0 {
                        ui.weak("（未提取到行为事件）");
                    } else if let Some(group) = self.action_index.group_mut(player_uid) {
                        show_action_groups(ui, actions, group, player_uid, wrap);
                    }
                });
            ui.add_space(4.0);
        }
        for player in players {
            if tracks.iter().any(|track| {
                (!track.unique_id.is_empty() && track.unique_id == player.unique_id)
                    || track.name == player.player_name
            }) {
                continue;
            }
            let color = next_player_color(player.unit_type, &mut survivor_index);
            let header = format!("● {}  {}", player.player_name, role_label(player.unit_type));
            egui::CollapsingHeader::new(RichText::new(header).color(color).strong())
                .id_salt((
                    "analysis_named_player",
                    player.unique_id.as_str(),
                    player.player_name.as_str(),
                ))
                .default_open(false)
                .show(ui, |ui| {
                    if !player.unique_id.is_empty() {
                        ui.weak(format!("ID: {}", player.unique_id));
                    }
                    ui.weak("没有位置采样");
                });
            ui.add_space(4.0);
        }
        if !actions.is_empty() {
            let global_count = self
                .action_index
                .group(0)
                .map(|group| group.total)
                .unwrap_or(0);
            if global_count > 0 {
                if let Some(group) = self.action_index.group_mut(0) {
                    egui::CollapsingHeader::new(format!("未归属 / 全局事件 ({global_count})"))
                        .id_salt("analysis_global_actions")
                        .default_open(false)
                        .show(ui, |ui| {
                            show_action_groups(ui, actions, group, 0, wrap);
                        });
                }
            }
        }
    }

    /// Floating talent window, opened by double-clicking a player row.
    fn player_window(&mut self, context: &egui::Context) {
        let Some(player) = self.player_detail.clone() else {
            return;
        };
        let mut window_open = true;
        egui::Window::new(format!("玩家详情 - {}", player.player_name))
            .id(Id::unique("player_detail_window"))
            .open(&mut window_open)
            .default_size([450.0, 500.0])
            .resizable(true)
            .show(context, |ui| {
                ui.group(|ui| {
                    if player.unique_id.is_empty() {
                        ui.label("ID: （未记录）");
                    } else {
                        ui.label(format!("ID: {}", player.unique_id));
                    }
                    ui.label(format!("昵称: {}", player.player_name));
                    let role = if player.unit_type == 1 {
                        "监管者"
                    } else {
                        "求生者"
                    };
                    ui.label(format!("阵营: {role}"));
                });
                ui.add_space(6.0);
                ui.label(RichText::new("天赋配置 (所有页):").strong());
                ScrollArea::vertical()
                    .id_salt("player_talents")
                    .max_height(360.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        // Keep tall CJK glyphs away from the clip edge.
                        ui.add_space(4.0);
                        if player.talents_pages.is_empty() {
                            ui.label("（无天赋数据）");
                        }
                        for page in &player.talents_pages {
                            ui.label(
                                RichText::new(format!("===== 第 {} 页 =====", page.page_number))
                                    .monospace()
                                    .strong(),
                            );
                            if page.talents.is_empty() {
                                ui.label(RichText::new("  (无加点)").monospace());
                            } else {
                                for (name, level) in &page.talents {
                                    ui.label(RichText::new(format!("  {name}{level}")).monospace());
                                }
                            }
                            ui.add_space(4.0);
                        }
                    });
            });
        if !window_open {
            self.player_detail = None;
        }
    }
}

fn result_color(escape_count: i64) -> Color32 {
    match escape_count {
        4 | 3 => COLOR_SUCCESS,
        1 => COLOR_WARNING,
        0 => COLOR_DANGER,
        _ => Color32::GRAY,
    }
}

/// Formats one action row exactly like the original `format!` line without
/// going through multiple temporary allocations.
fn format_action_line(out: &mut String, action: &crate::battle_log::PlayerAction) {
    out.clear();
    out.push('[');
    crate::battle_log::BattleLog::push_time(out, action.t);
    out.push_str("] ");
    out.push_str(&action.title);
    out.push_str("  ");
    out.push_str(&action.detail);
}

/// Nested dropdowns of raw behavior events, one per coarse event kind.
/// `wrap` lets long events flow onto several lines; otherwise rows stay on
/// one truncated line with the full text on hover.
fn show_action_groups(
    ui: &mut Ui,
    actions: &[crate::battle_log::PlayerAction],
    group: &mut UidActionGroup,
    scope: i64,
    wrap: bool,
) {
    if group.total == 0 {
        ui.weak("（未提取到行为事件）");
        return;
    }
    let row_height =
        ui.text_style_height(&egui::TextStyle::Monospace) + ui.spacing().item_spacing.y;
    // Long single-line lists are virtualised so expanding an 800-tick stream
    // only lays out the visible rows. Wrapped rows also use viewport
    // virtualisation now (their heights are measured once per width), so a
    // 20k-event group no longer lays out every row on every frame.
    const VIRTUALIZE_ABOVE: usize = 60;
    for kind_group in &mut group.kinds {
        let ActionKindGroup {
            kind,
            rows,
            header,
            layout_width,
            row_offsets,
        } = kind_group;
        egui::CollapsingHeader::new(header.as_str())
            .id_salt(("analysis_actions", scope, *kind))
            .show(ui, |ui| {
                let mut line = String::new();
                let mut show_row = |ui: &mut Ui, action: &crate::battle_log::PlayerAction| {
                    format_action_line(&mut line, action);
                    let text = RichText::new(line.as_str())
                        .monospace()
                        .color(ui.visuals().text_color());
                    if wrap {
                        ui.add(egui::Label::new(text).wrap());
                    } else {
                        let response = ui.add(egui::Label::new(text).truncate());
                        // Build the tooltip text only while actually hovered;
                        // `on_hover_text` clones the string eagerly otherwise.
                        if response.hovered() {
                            response.on_hover_text(line.as_str());
                        }
                    }
                };
                if rows.len() > VIRTUALIZE_ABOVE {
                    let scroll = ScrollArea::vertical()
                        .id_salt(("analysis_actions", scope, *kind, "rows"))
                        .max_height(row_height * 14.0)
                        .auto_shrink([false, true]);
                    if wrap {
                        scroll.show_viewport(ui, |ui, viewport| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            let width = ui.available_width();
                            // Measure wrapped row heights only when the row
                            // set or the available width changed. The galleys
                            // are cached by egui so this is a one-time cost.
                            if (*layout_width - width).abs() > 0.5
                                || row_offsets.len() != rows.len() + 1
                            {
                                let font_id = egui::TextStyle::Monospace.resolve(ui.style());
                                let color = ui.visuals().text_color();
                                let spacing = ui.spacing().item_spacing.y;
                                row_offsets.clear();
                                row_offsets.reserve(rows.len() + 1);
                                let mut offset = 0.0f32;
                                row_offsets.push(0.0);
                                let mut line = String::new();
                                for &row in rows.iter() {
                                    format_action_line(&mut line, &actions[row as usize]);
                                    let galley = ui.ctx().fonts_mut(|fonts| {
                                        fonts.layout(line.clone(), font_id.clone(), color, width)
                                    });
                                    offset += galley.size().y + spacing;
                                    row_offsets.push(offset);
                                }
                                *layout_width = width;
                            }
                            let total = row_offsets.last().copied().unwrap_or(0.0);
                            ui.set_height(total);
                            let top = ui.max_rect().top();
                            let view_top = viewport.min.y;
                            let view_bottom = viewport.max.y;
                            let spacing = ui.spacing().item_spacing.y;
                            let mut index = row_offsets
                                .partition_point(|&offset| offset <= view_top)
                                .saturating_sub(1);
                            let mut line = String::new();
                            while index < rows.len() && row_offsets[index] < view_bottom {
                                let y0 = top + row_offsets[index];
                                let y1 = top + row_offsets[index + 1];
                                let rect =
                                    egui::Rect::from_x_y_ranges(ui.max_rect().x_range(), y0..=y1);
                                let action = &actions[rows[index] as usize];
                                ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
                                    ui.spacing_mut().item_spacing.y = spacing;
                                    format_action_line(&mut line, action);
                                    let text = RichText::new(line.as_str())
                                        .monospace()
                                        .color(ui.visuals().text_color());
                                    ui.add(egui::Label::new(text).wrap());
                                });
                                index += 1;
                            }
                        });
                    } else {
                        scroll.show_rows(ui, row_height, rows.len(), |ui, range| {
                            ui.spacing_mut().item_spacing.y = 0.0;
                            for &row in &rows[range] {
                                show_row(ui, &actions[row as usize]);
                            }
                        });
                    }
                } else {
                    for &row in rows.iter() {
                        show_row(ui, &actions[row as usize]);
                    }
                }
            });
    }
}

/// Chinese role label of one player.
fn role_label(unit_type: i64) -> &'static str {
    if unit_type == 1 {
        "监管者"
    } else {
        "求生者"
    }
}

/// Position inside the match footprint as `(0..1, 0..1)` fractions.
fn relative_position(bounds: (f64, f64, f64, f64), x: f64, z: f64) -> (f32, f32) {
    let (min_x, max_x, min_z, max_z) = bounds;
    let fx = if max_x > min_x {
        ((x - min_x) / (max_x - min_x)).clamp(0.0, 1.0)
    } else {
        0.5
    };
    let fz = if max_z > min_z {
        ((z - min_z) / (max_z - min_z)).clamp(0.0, 1.0)
    } else {
        0.5
    };
    (fx as f32, fz as f32)
}

/// Chinese label for a `total_info.markers` type.
fn marker_label(kind: &str) -> String {
    match kind {
        "cipher_done" => "密码机完成".to_string(),
        "cipher_done_all" => "全部密码机".to_string(),
        "gate_open" => "大门开启".to_string(),
        "escape" => "逃生".to_string(),
        "die" => "倒地/淘汰".to_string(),
        "chair" => "上椅".to_string(),
        "rescue" => "救人".to_string(),
        other => other.to_string(),
    }
}

fn date_key(info: &ReplayInfo) -> (i64, i64, String) {
    let mut parts = info.date_str.split('月');
    let month = parts
        .next()
        .and_then(|text| text.trim().parse::<i64>().ok())
        .unwrap_or(0);
    let day = parts
        .next()
        .and_then(|text| text.trim_end_matches('日').trim().parse::<i64>().ok())
        .unwrap_or(0);
    (month, day, info.time_str.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app_with_rows() -> App {
        let context = egui::Context::default();
        let worker = Worker::spawn(context);
        let rows = [
            ("new", "11月2日", "23-00-00", 4, "红教堂"),
            ("old", "11月1日", "23-59-59", 1, "军工厂"),
            ("zero", "10月9日", "01-00-00", 0, "湖景村"),
        ]
        .into_iter()
        .map(|(folder, date, time, escapes, map)| {
            let info = ReplayInfo {
                folder_name: folder.to_string(),
                mode_name: "排位模式".to_string(),
                date_str: date.to_string(),
                time_str: time.to_string(),
                result_str: format!("{escapes}跑"),
                map_name: map.to_string(),
                escape_count: escapes,
                display_line: format!("{date}-{time}-{escapes}跑-{map}"),
            };
            Row {
                date_key: date_key(&info),
                hay: format!("{folder} {map} {escapes}跑").to_lowercase(),
                info,
                folder: PathBuf::from(folder),
                size: None,
            }
        })
        .collect();
        App {
            rows,
            ..App::blank(Config::default(), worker)
        }
    }

    #[test]
    fn shown_rows_reuse_index_until_filter_changes() {
        let mut app = app_with_rows();
        app.rebuild_shown();
        assert_eq!(app.shown, vec![0, 1, 2]);

        app.rows.swap(0, 2);
        app.rebuild_shown();
        assert_eq!(app.shown, vec![0, 1, 2], "unchanged key reuses old index");
        app.rows.swap(0, 2);

        app.query = "red".to_string();
        app.rebuild_shown();
        assert!(app.shown.is_empty());
        app.query = "红教堂".to_string();
        app.rebuild_shown();
        assert_eq!(app.shown, vec![0]);

        app.query.clear();
        app.filter = ResultFilter::High;
        app.rebuild_shown();
        assert_eq!(app.shown, vec![0]);
    }

    fn shown_folders(app: &App) -> Vec<&str> {
        app.shown
            .iter()
            .map(|index| app.rows[*index].info.folder_name.as_str())
            .collect()
    }

    #[test]
    fn date_sort_uses_the_cached_numeric_key() {
        let mut app = app_with_rows();
        app.rebuild_shown();
        assert_eq!(shown_folders(&app), vec!["new", "old", "zero"]);
        app.sort_desc = false;
        app.rebuild_shown();
        assert_eq!(shown_folders(&app), vec!["zero", "old", "new"]);
    }

    #[test]
    fn experimental_analysis_state_is_tied_to_the_open_replay() {
        let mut app = app_with_rows();
        app.open_detail(0);
        app.open_analysis();
        assert!(app.detail_open);
        assert!(app.analysis_open);
        assert!(app.analysis_needs_show);
        // The inline map is the default; the standalone viewport is opt-in.
        assert!(!app.map_window_open);
        assert!(!app.map_needs_show);
        assert_eq!(app.map_zoom, MAP_MIN_ZOOM);
        assert_eq!(app.map_pan, egui::Vec2::ZERO);

        app.set_map_window_open(true);
        assert!(app.map_window_open);
        assert!(app.map_needs_show);
        app.set_map_window_open(false);
        assert!(!app.map_window_open);
        assert!(!app.map_needs_show);
        app.set_map_window_open(true);

        app.close_analysis();
        assert!(app.detail_open);
        assert!(!app.analysis_open);
        assert!(!app.analysis_needs_show);
        assert!(!app.map_window_open);
        assert!(!app.map_needs_show);

        app.open_analysis();
        app.close_detail();
        assert!(!app.detail_open);
        assert!(!app.analysis_open);
        assert!(!app.map_window_open);
        assert!(!app.map_needs_show);
    }

    #[test]
    fn bundled_map_textures_resolve_for_known_maps() {
        let mut app = app_with_rows();
        let context = egui::Context::default();
        let status = app
            .resolve_map_texture(&context, "红教堂")
            .expect("red church ships in the binary");
        assert!(status.size[0] > 0 && status.size[1] > 0);
        assert!(app.map_cache.is_some());
        // A second call reuses the cache instead of decoding again.
        assert!(app.resolve_map_texture(&context, "红教堂").is_ok());
    }

    #[test]
    fn map_style_switch_reloads_and_falls_back_to_radar() {
        let mut app = app_with_rows();
        let context = egui::Context::default();
        let detail = app.resolve_map_texture(&context, "红教堂").expect("detail");
        assert_eq!(detail.style, MapStyle::Detail);

        app.map_style = MapStyle::Radar;
        let radar = app.resolve_map_texture(&context, "红教堂").expect("radar");
        assert_eq!(radar.style, MapStyle::Radar);

        app.map_style = MapStyle::Detail;
        let fallback = app
            .resolve_map_texture(&context, "闪金石窟")
            .expect("radar fallback");
        assert_eq!(fallback.style, MapStyle::Radar);
        assert_eq!(fallback.floor_label, None);
    }

    #[test]
    fn floor_switch_reloads_and_clamps() {
        let mut app = app_with_rows();
        let context = egui::Context::default();
        let outdoor = app
            .resolve_map_texture(&context, "圣心医院")
            .expect("outdoor");
        assert_eq!(outdoor.style, MapStyle::Detail);
        assert_eq!(outdoor.floor_label, Some("户外"));

        app.map_floor = 1;
        let first = app.resolve_map_texture(&context, "圣心医院").expect("1F");
        assert_eq!(first.floor_label, Some("1F"));
        app.map_floor = 2;
        let second = app.resolve_map_texture(&context, "圣心医院").expect("2F");
        assert_eq!(second.floor_label, Some("2F"));

        // Out-of-range floor falls back to 户外 and updates the selection.
        app.map_floor = 9;
        let reset = app
            .resolve_map_texture(&context, "圣心医院")
            .expect("reset");
        assert_eq!(reset.floor_label, Some("户外"));
        assert_eq!(app.map_floor, 0);

        // 永眠镇 exposes 户外 / 2F only; switching from 圣心 2F (index 2) to
        // the two-floor list resets to 户外.
        app.map_floor = 2;
        let yong = app.resolve_map_texture(&context, "永眠镇").expect("yong");
        assert_eq!(yong.floor_label, Some("户外"));
        assert_eq!(app.map_floor, 0);
    }

    #[test]
    fn unknown_map_names_report_a_readable_error() {
        let mut app = app_with_rows();
        let context = egui::Context::default();
        let error = app
            .resolve_map_texture(&context, "不存在的地图")
            .expect_err("unknown maps have no bundled art");
        assert!(error.contains("内置地图资源"), "{error}");
    }

    #[test]
    fn closing_the_detail_window_drops_the_cached_map() {
        let mut app = app_with_rows();
        let context = egui::Context::default();
        app.open_detail(0);
        app.open_analysis();
        let _ = app.resolve_map_texture(&context, "红教堂");
        assert!(app.map_cache.is_some());
        app.close_detail();
        assert!(app.map_cache.is_none());
    }

    #[test]
    fn background_prefetch_warms_every_floor_texture() {
        let mut app = app_with_rows();
        app.open_detail(0); // 红教堂: 2 detail floors + radar
        app.ensure_map_prefetch("红教堂");
        let expected = super::super::maps::cache_keys("红教堂");
        assert_eq!(expected.len(), 3);

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let ready = |app: &App| {
            expected.iter().all(|&(style, floor)| {
                app.map_caches.iter().any(|cache| {
                    cache.key.0 == "红教堂"
                        && cache.key.1 == style
                        && cache.key.2 == floor
                        && cache.texture.is_some()
                })
            })
        };
        while std::time::Instant::now() < deadline && !ready(&app) {
            app.consume();
            std::thread::sleep(Duration::from_millis(5));
        }
        app.consume();
        assert!(
            ready(&app),
            "prefetch should upload every floor and radar texture"
        );
        assert!(
            app.prefetching.is_empty(),
            "all in-flight prefetch keys settle"
        );

        // Subsequent floor switches resolve from the warmed LRU without
        // decoding anything, in every style/floor combination.
        let context = egui::Context::default();
        for (style, floor) in expected {
            app.map_style = style;
            app.map_floor = floor;
            let status = app
                .resolve_map_texture(&context, "红教堂")
                .expect("prefetched floor resolves");
            assert!(status.size[0] > 0 && status.size[1] > 0);
        }
    }

    #[test]
    fn each_survivor_gets_a_distinct_marker_color() {
        let hunter = player_color(1, 0);
        assert_eq!(hunter, player_color(1, 5), "hunter keeps one red marker");
        let palette = &super::super::analysis_image::SURVIVOR_COLORS;
        let survivors: Vec<Color32> = (0..palette.len())
            .map(|index| player_color(2, index))
            .collect();
        for left in 0..survivors.len() {
            assert_ne!(survivors[left], hunter, "survivors differ from the hunter");
            for right in left + 1..survivors.len() {
                assert_ne!(
                    survivors[left], survivors[right],
                    "survivor {left} and {right} share a colour"
                );
            }
        }
    }

    #[test]
    fn map_zoom_is_clamped_preserves_focus_and_bounds_pan() {
        let mut app = app_with_rows();
        let view = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 800.0));
        let fit = egui::vec2(800.0, 600.0);

        // Zooming around the viewport center keeps the map centred.
        app.zoom_map_at(2.0, view.center(), view, fit);
        assert!((app.map_zoom - 2.0).abs() < 1e-4);
        assert!(app.map_pan.length() < 1e-3);

        // Zooming out below 100% clamps back to the fitted whole-map view.
        app.zoom_map_at(0.01, view.center(), view, fit);
        assert_eq!(app.map_zoom, MAP_MIN_ZOOM);
        assert_eq!(app.map_pan, egui::Vec2::ZERO);

        // Zooming in never exceeds the maximum.
        app.zoom_map_at(1000.0, view.center(), view, fit);
        assert_eq!(app.map_zoom, MAP_MAX_ZOOM);

        // Panning is clamped so the zoomed picture always covers the viewport.
        app.map_pan = egui::vec2(10_000.0, -10_000.0);
        app.clamp_map_pan(view.size(), fit);
        let displayed = fit * app.map_zoom;
        let max_x = (displayed.x - view.width()) * 0.5;
        let max_y = (displayed.y - view.height()) * 0.5;
        assert!((app.map_pan.x - max_x).abs() < 1e-3);
        assert!((app.map_pan.y + max_y).abs() < 1e-3);

        // Zooming at an off-center focus keeps that image fraction in place.
        let mut app = app_with_rows();
        let focus = egui::pos2(250.0, 200.0);
        // At 100% the 800x600 picture sits centred at (100, 100)..(900, 700):
        // focus is fraction (0.1875, 0.1667) into the picture.
        app.zoom_map_at(2.0, focus, view, fit);
        let displayed = fit * app.map_zoom;
        let frac_x = 150.0 / 800.0;
        let frac_y = 100.0 / 600.0;
        let expected_min = egui::pos2(
            focus.x - frac_x * displayed.x,
            focus.y - frac_y * displayed.y,
        );
        let expected_center = expected_min + displayed * 0.5;
        let expected_pan = expected_center - view.center();
        assert!((app.map_pan.x - expected_pan.x).abs() < 0.01);
        assert!((app.map_pan.y - expected_pan.y).abs() < 0.01);
    }

    #[test]
    fn main_ui_lays_out_and_scrolls_a_large_list() {
        let mut app = app_with_rows();
        for index in 0..250 {
            let folder = format!("synthetic-{index:03}");
            let info = ReplayInfo {
                folder_name: folder.clone(),
                mode_name: "匹配模式".to_string(),
                date_str: format!("{}-{}日", index % 12 + 1, index % 28 + 1),
                time_str: "12-00-00".to_string(),
                result_str: "2跑".to_string(),
                map_name: "红教堂".to_string(),
                escape_count: 2,
                display_line: "12月1日-12-00-00-2跑-红教堂".to_string(),
            };
            app.rows.push(Row {
                date_key: date_key(&info),
                hay: format!("{folder} 红教堂 2跑"),
                info,
                folder: PathBuf::from(folder),
                size: Some(1024),
            });
        }
        let context = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 720.0),
            )),
            ..Default::default()
        };
        let mut output = context.run_ui(input, |ui| app.ui(ui));
        output.textures_delta.clear();
        assert_eq!(app.rows.len(), 253);
        assert_eq!(app.shown.len(), 253);
    }

    #[test]
    fn closing_analysis_viewport_does_not_rearm_close() {
        let context = egui::Context::default();
        context.set_embed_viewports(false);
        let worker = Worker::spawn(context.clone());
        let rows = app_with_rows().rows;
        let mut app = App {
            rows,
            ..App::blank(Config::default(), worker)
        };
        app.detail_index = Some(0);
        app.detail_open = true;
        app.analysis_open = true;
        app.analysis_map_name = Some(Arc::from(""));
        app.analysis_folder_name = "new".to_string();
        app.players.insert(
            PathBuf::from("new"),
            PlayersState::Ready(Arc::new(Vec::new())),
        );
        let shared = app.into_shared();

        let root_info = || egui::ViewportInfo {
            parent: None,
            ..Default::default()
        };
        let analysis_info = |events: Vec<egui::ViewportEvent>| egui::ViewportInfo {
            parent: Some(egui::ViewportId::ROOT),
            events,
            ..Default::default()
        };
        let root_input = |analysis_events: Vec<egui::ViewportEvent>| egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 900.0),
            )),
            viewport_id: egui::ViewportId::ROOT,
            viewports: [
                (egui::ViewportId::ROOT, root_info()),
                (analysis_viewport_id(), analysis_info(analysis_events)),
            ]
            .into_iter()
            .collect(),
            ..Default::default()
        };

        let mut first = context.run_ui(root_input(Vec::new()), |ui| lock_app(&shared).ui(ui));
        first.textures_delta.clear();
        assert!(first.viewport_output.contains_key(&analysis_viewport_id()));
        let callback = first.viewport_output[&analysis_viewport_id()]
            .viewport_ui_cb
            .clone()
            .expect("analysis viewport is deferred");

        // Simulate the OS close button: the child pass sees `close_requested`.
        let child_input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 800.0),
            )),
            viewport_id: analysis_viewport_id(),
            viewports: [
                (egui::ViewportId::ROOT, root_info()),
                (
                    analysis_viewport_id(),
                    analysis_info(vec![egui::ViewportEvent::Close]),
                ),
            ]
            .into_iter()
            .collect(),
            ..Default::default()
        };
        let mut child = context.run_ui(child_input, |ui| callback(ui));
        child.textures_delta.clear();
        assert!(!lock_app(&shared).analysis_open, "close_analysis ran");
        // Sending `ViewportCommand::Close` would push another `Close` event
        // onto this viewport next pass, trapping it in a repaint loop.
        let commands = &child.viewport_output[&analysis_viewport_id()].commands;
        assert!(
            !commands.contains(&egui::ViewportCommand::Close),
            "closing child must not re-arm its own close event: {commands:?}"
        );

        // The root pass must stop registering the closed analysis viewport;
        // that is what makes the backend destroy the native window.
        let mut second = context.run_ui(root_input(Vec::new()), |ui| lock_app(&shared).ui(ui));
        second.textures_delta.clear();
        assert!(
            !second.viewport_output.contains_key(&analysis_viewport_id()),
            "closed analysis viewport still emitted: {:?}",
            second.viewport_output.keys().collect::<Vec<_>>()
        );
    }
}
