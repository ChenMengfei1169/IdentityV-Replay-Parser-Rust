//! Main window: directory pickers, replay list and match detail windows.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use eframe::egui::{
    self, Align, Button, Color32, ComboBox, Grid, Id, Layout, RichText, ScrollArea, Sense,
    TextEdit, Ui,
};

use crate::core::{PlayerGeniusInfo, ReplayInfo};

use super::config::Config;
use super::jobs::{Job, Msg, Worker};

/// Maximum number of activity log lines kept in memory.
const MAX_LOG_LINES: usize = 500;
/// Repaint cadence while a background job is running.
const REPAINT_INTERVAL: Duration = Duration::from_millis(120);
const COLOR_SUCCESS: Color32 = Color32::from_rgb(126, 211, 143);
const COLOR_WARNING: Color32 = Color32::from_rgb(236, 191, 100);
const COLOR_DANGER: Color32 = Color32::from_rgb(240, 122, 122);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SortKey {
    Date,
    Escapes,
    Map,
    Mode,
    Folder,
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
}

#[derive(Clone)]
pub enum PlayersState {
    Loading,
    Ready(Vec<PlayerGeniusInfo>),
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
    busy: Option<String>,
    status: String,
    logs: Vec<LogEntry>,
    players: HashMap<PathBuf, PlayersState>,
    detail_index: Option<usize>,
    detail_open: bool,
    player_detail: Option<PlayerGeniusInfo>,
}

impl App {
    pub fn new(creation_context: &eframe::CreationContext<'_>) -> App {
        super::fonts::install(&creation_context.egui_ctx);
        creation_context.egui_ctx.set_visuals(egui::Visuals::dark());
        let config = Config::load();
        let worker = Worker::spawn(creation_context.egui_ctx.clone());
        let mut app = App {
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
            busy: None,
            status: String::new(),
            logs: Vec::new(),
            players: HashMap::new(),
            detail_index: None,
            detail_open: false,
            player_detail: None,
        };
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
        self.player_detail = None;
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
        self.selected = None;
        self.players.clear();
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
        self.worker.submit(Job::Export {
            root,
            items,
            out_dir,
            force,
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
                    self.players.insert(folder, PlayersState::Ready(players));
                }
                Msg::PlayersFailed(folder, error) => {
                    self.players.insert(folder, PlayersState::Failed(error));
                }
                Msg::Notice(text) => self.notify(LogLevel::Error, text),
            }
        }
    }

    fn rebuild_shown(&mut self) {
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
                    SortKey::Date => date_key(&a.info).cmp(&date_key(&b.info)),
                });
            if a.info.is_error() == b.info.is_error() && desc {
                primary.reverse()
            } else {
                primary
            }
        });
        self.shown = shown;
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
            context.memory_mut(|memory| memory.request_focus(Id::new("search_box")));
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
            let shown = self.shown.clone();
            ScrollArea::vertical()
                .id_salt("replay_rows")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for index in shown {
                        self.replay_row(ui, index);
                        ui.add_space(4.0);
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
                        .id(Id::new("search_box"))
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

    /// Native detail window (an independent viewport), opened by double-clicking
    /// a replay row. It starts at the main window size and can be moved freely.
    fn detail_window(&mut self, context: &egui::Context) {
        let Some(index) = self.detail_index else {
            return;
        };
        if !self.detail_open {
            return;
        }
        let Some(row) = self.rows.get(index) else {
            self.close_detail();
            return;
        };
        let info = row.info.clone();
        let folder = row.folder.clone();
        let players_state = self.players.get(&folder).cloned();
        let main_size = context.content_rect().size();
        let viewport_id = egui::ViewportId::from_hash_of("idv_replay_detail");
        let builder = egui::ViewportBuilder::default()
            .with_title(format!("录像详情 - {}", info.folder_name))
            .with_inner_size(main_size)
            .with_min_inner_size([640.0, 480.0]);
        let mut close_requested = false;
        let mut requested_player: Option<PlayerGeniusInfo> = None;

        context.show_viewport_immediate(viewport_id, builder, |ui, _class| {
            if ui.ctx().input(|input| input.viewport().close_requested()) {
                close_requested = true;
                return;
            }
            if ui
                .ctx()
                .input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
            {
                if self.player_detail.is_some() {
                    self.player_detail = None;
                } else {
                    close_requested = true;
                }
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
                        let _ = ui.button("对局过程");
                    }
                    if ui.button("打开文件夹").clicked() {
                        let _ = std::process::Command::new("explorer").arg(&folder).spawn();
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
                                        for player in players {
                                            let role = if player.unit_type == 1 {
                                                "监管者"
                                            } else {
                                                "求生者"
                                            };
                                            let text = format!(
                                                "{}   {}   {}",
                                                player.player_name, role, player.unique_id
                                            );
                                            if ui.selectable_label(false, text).double_clicked() {
                                                requested_player = Some(player.clone());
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
        });

        if close_requested {
            self.close_detail();
            return;
        }
        if let Some(player) = requested_player {
            self.player_detail = Some(player);
        }
    }

    /// Floating talent window, opened by double-clicking a player row.
    fn player_window(&mut self, context: &egui::Context) {
        let Some(player) = self.player_detail.clone() else {
            return;
        };
        let mut window_open = true;
        egui::Window::new(format!("玩家详情 - {}", player.player_name))
            .id(Id::new("player_detail_window"))
            .open(&mut window_open)
            .default_size([450.0, 500.0])
            .resizable(true)
            .show(context, |ui| {
                ui.group(|ui| {
                    ui.label(format!("ID: {}", player.unique_id));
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
