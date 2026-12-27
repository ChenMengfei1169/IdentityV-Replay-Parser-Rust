//! Replay parsing logic: the port of the Python core module.
//!
//! Every getter mirrors the original method, including the exception messages,
//! because the CLI prints them verbatim and the regression suite compares them
//! against CPython.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use rayon::prelude::*;

use crate::log::{
    capture_start, capture_take, emit_captured, log_debug, log_error, log_info, log_warning,
};
use crate::names::{find_genius_name, find_map_name, find_mode_name, is_escape_res_type};
use crate::pickle::{pickle_to_file, unpickle, unpickle_file};
use crate::text::{parse_signed_digits, path_to_utf8, split};
use crate::value::{Dict, Value, py_repr, py_str};

/// The game file name every replay folder must contain.
const GAME_INFO: &str = "game_info.txt";

/// Protocol version used when writing vmap.txt. The Python original writes the
/// interpreter default (5); protocol 2 keeps the file readable by older clients
/// while staying byte-for-byte reusable, which is what the C++ port does too.
const VMAP_PROTOCOL: u8 = 2;

/// A Python exception raised by the parser, rendered as str(exception).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayError {
    pub message: String,
}

impl ReplayError {
    pub fn new(message: impl Into<String>) -> ReplayError {
        ReplayError {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ReplayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ReplayError {}

pub type ReplayResult<T> = Result<T, ReplayError>;

/// Python's str(KeyError(text)): the argument goes through repr().
fn key_error(text: &str) -> String {
    py_repr(&Value::from_str(text))
}

/// One parsed replay, shaped like the ReplayInfo TypedDict.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReplayInfo {
    pub folder_name: String,
    pub mode_name: String,
    pub date_str: String,
    pub time_str: String,
    pub result_str: String,
    pub map_name: String,
    pub escape_count: i64,
    pub display_line: String,
}

impl ReplayInfo {
    pub fn is_error(&self) -> bool {
        self.mode_name == "ERROR" || self.display_line.starts_with("ERROR:")
    }
}

/// One talent page of a player build.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GeniusPage {
    pub page_number: i64,
    pub talents: Vec<(String, i64)>,
}

/// One player's talent configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlayerGeniusInfo {
    pub unique_id: String,
    pub player_name: String,
    /// 1 = hunter, 2 = survivor.
    pub unit_type: i64,
    pub talents_pages: Vec<GeniusPage>,
}

/// Reads one replay folder, lazily loading game_info.txt.
pub struct ReplayParser {
    folder_path: PathBuf,
    game_data: Option<Value>,
}

impl ReplayParser {
    pub fn new(folder_path: impl Into<PathBuf>) -> ReplayResult<ReplayParser> {
        let folder_path = folder_path.into();
        if !folder_path.is_dir() {
            return Err(ReplayError::new(format!(
                "Folder not found: {}",
                path_to_utf8(&folder_path)
            )));
        }
        Ok(ReplayParser {
            folder_path,
            game_data: None,
        })
    }

    fn from_discovered(folder_path: PathBuf) -> ReplayParser {
        ReplayParser {
            folder_path,
            game_data: None,
        }
    }

    pub fn parse_game_info(&mut self) -> ReplayResult<()> {
        let info_path = self.folder_path.join(GAME_INFO);
        // A single open handle supplies both the file-type check and size
        // used to preallocate. The previous implementation used extra path
        // metadata calls for every replay in a batch.
        let missing = || {
            ReplayError::new(format!(
                "Missing game_info.txt in {}",
                path_to_utf8(&self.folder_path)
            ))
        };
        let mut file = match std::fs::File::open(&info_path) {
            Ok(file) => file,
            Err(_) => return Err(missing()),
        };
        let metadata = match file.metadata() {
            Ok(metadata) if metadata.is_file() => metadata,
            _ => return Err(missing()),
        };
        let mut data = Vec::with_capacity(metadata.len() as usize);
        if let Err(error) = file.read_to_end(&mut data) {
            return Err(ReplayError::new(format!(
                "Failed to unpickle {}: cannot open {}: {}",
                path_to_utf8(&info_path),
                path_to_utf8(&info_path),
                error
            )));
        }
        match unpickle(&data) {
            Ok(data) => {
                self.game_data = Some(data);
                Ok(())
            }
            Err(error) => Err(ReplayError::new(format!(
                "Failed to unpickle {}: {}",
                path_to_utf8(&info_path),
                error
            ))),
        }
    }

    pub fn has_game_data(&self) -> bool {
        self.game_data.is_some()
    }

    pub fn game_data(&self) -> Option<&Value> {
        self.game_data.as_ref()
    }

    pub fn folder_path(&self) -> &Path {
        &self.folder_path
    }

    fn game_dict(&self) -> ReplayResult<&Dict> {
        match self.game_data.as_ref() {
            None => Err(ReplayError::new(
                "game_data not loaded. Call parse_game_info() first.",
            )),
            Some(value) => match value.as_dict() {
                Some(dict) => Ok(dict),
                None => Err(ReplayError::new("game_data is not a dict")),
            },
        }
    }

    pub fn get_escape_count(&self) -> ReplayResult<i64> {
        let data = self.game_dict()?;
        let mut count = 0;
        for entry in player_result_dicts(data) {
            let Some(unit_type) = entry.find("utype") else {
                continue;
            };
            let Some(res_type) = entry.find("res_type") else {
                continue;
            };
            if unit_type.as_int_or(-1) != 2 {
                continue;
            }
            if res_type.is_int() && is_escape_res_type(res_type.as_int_or(-1)) {
                count += 1;
            }
        }
        Ok(count)
    }

    pub fn get_match_type_id(&self) -> ReplayResult<i64> {
        let data = self.game_dict()?;
        match data.find("match_type") {
            None => Err(ReplayError::new(key_error(
                "'match_type' not found in game_data.",
            ))),
            Some(value) if value.is_none() => Err(ReplayError::new(key_error(
                "'match_type' not found in game_data.",
            ))),
            Some(value) => Ok(value.as_int_or(-1)),
        }
    }

    pub fn get_mode_name(&self) -> ReplayResult<String> {
        let match_type = self.get_match_type_id()?;
        match find_mode_name(match_type) {
            Some(name) => Ok(name.to_string()),
            None => Ok(format!("模式{}", match_type)),
        }
    }

    pub fn get_result_text(&self) -> ReplayResult<String> {
        Ok(format!("{}跑", self.get_escape_count()?))
    }

    pub fn get_map_name(&self) -> ReplayResult<String> {
        let data = self.game_dict()?;
        let scene_id = optional(data, "scene_id").or_else(|| optional(data, "scene_id_copy"));
        let Some(scene_id) = scene_id else {
            return Err(ReplayError::new(key_error(
                "Neither 'scene_id' nor 'scene_id_copy' found in game_data.",
            )));
        };
        let id = scene_id.as_int_or(-1);
        match find_map_name(id) {
            Some(name) => Ok(name.to_string()),
            None => Ok(format!("未知地图({})", id)),
        }
    }

    pub fn get_date_time(&self) -> ReplayResult<(String, String)> {
        let data = self.game_dict()?;
        let save_time = match optional(data, "game_save_time") {
            Some(value) => match value.as_str() {
                Some(text) => text,
                None => {
                    return Err(ReplayError::new(key_error(
                        "'game_save_time' not found in game_data.",
                    )));
                }
            },
            None => {
                return Err(ReplayError::new(key_error(
                    "'game_save_time' not found in game_data.",
                )));
            }
        };
        let parts = split(save_time, '_');
        let parsed = parse_game_save_time(save_time, &parts);
        match parsed {
            Ok(value) => Ok(value),
            Err(message) => Err(ReplayError::new(format!(
                "Failed to parse game_save_time '{}': {}",
                save_time, message
            ))),
        }
    }

    pub fn get_display_line(&self) -> ReplayResult<String> {
        let (date_str, time_str) = self.get_date_time()?;
        let result_str = self.get_result_text()?;
        let map_str = self.get_map_name()?;
        Ok(format!(
            "{}-{}-{}-{}",
            date_str, time_str, result_str, map_str
        ))
    }

    pub fn get_all_info(&self) -> ReplayResult<ReplayInfo> {
        // The original evaluates the getters in this order, so the first failing
        // one decides the error message.
        let (date_str, time_str) = self.get_date_time()?;
        let escape_count = self.get_escape_count()?;
        let result_str = format!("{}跑", escape_count);
        let map_name = self.get_map_name()?;
        let mode_name = self.get_mode_name()?;
        let display_line = format!("{}-{}-{}-{}", date_str, time_str, result_str, map_name);
        let info = ReplayInfo {
            folder_name: folder_name(&self.folder_path),
            mode_name,
            date_str,
            time_str,
            result_str,
            map_name,
            escape_count,
            display_line,
        };
        log_debug(&format!(
            "Parsed {}: escape_count={}",
            info.folder_name, escape_count
        ));
        Ok(info)
    }

    pub fn get_players_genius(&self) -> ReplayResult<Vec<PlayerGeniusInfo>> {
        let data = self.game_dict()?;
        let mut out = Vec::new();

        // unique_id (as str) -> player_name, kept in file order so a duplicate id
        // resolves the way the Python dict does (last assignment wins).
        let mut name_map: Vec<(String, String)> = Vec::new();
        for entry in player_result_dicts(data) {
            let key = match entry.find("unique_id") {
                Some(value) => py_str(value),
                None => String::new(),
            };
            let name = match entry.find("player_name") {
                Some(value) => py_str(value),
                None => "未知".to_string(),
            };
            name_map.push((key, name));
        }
        let lookup_name = |key: &str| -> String {
            let mut found = "未知".to_string();
            for (name_key, name_value) in &name_map {
                if name_key == key {
                    found = name_value.clone();
                }
            }
            found
        };

        // Genius data is keyed by real account id; AI-controlled units (for
        // example a bot hunter) only appear in `all_player_result` and have no
        // talent pages. Remember their pids so they can be appended below.
        let mut covered_pids: Vec<i64> = Vec::new();
        let Some(genius_data) = data.find("genius_data").and_then(Value::as_dict) else {
            return Ok(out);
        };
        for (uid_key, genius_info) in &genius_data.items {
            let uid_str = py_str(uid_key);
            let mut info = PlayerGeniusInfo {
                unique_id: uid_str.clone(),
                player_name: lookup_name(&uid_str),
                unit_type: 0,
                talents_pages: Vec::new(),
            };
            let Some(entry) = genius_info.as_dict() else {
                out.push(info);
                continue;
            };
            info.unit_type = int_field(entry, "unit_type", 0);
            let unit_type = info.unit_type;
            if let Some(pid) = entry.find("pid").and_then(Value::as_int) {
                covered_pids.push(pid);
            }

            let mut pages: Vec<(i64, &Value)> = Vec::new();
            if let Some(show) = entry.find("show_genius_dict").and_then(Value::as_dict) {
                for (page_key, talents) in &show.items {
                    let page_number = match page_key.as_str() {
                        Some(text) => parse_python_int(text).unwrap_or(0),
                        None => page_key.as_int_or(0),
                    };
                    pages.push((page_number, talents));
                }
            }
            // sorted() in Python is stable, and the page keys are unique anyway.
            pages.sort_by_key(|(page_number, _)| *page_number);

            for (page_number, talents) in pages {
                let mut page = GeniusPage {
                    page_number,
                    talents: Vec::new(),
                };
                if let Some(list) = talents.as_list() {
                    for talent in list {
                        let Some(pair) = talent.as_list() else {
                            continue;
                        };
                        if pair.len() < 2 {
                            continue;
                        }
                        let talent_id = pair[0].as_int_or(-1);
                        let level = pair[1].as_int_or(0);
                        let name = match find_genius_name(talent_id, unit_type) {
                            Some(name) => name.to_string(),
                            None => format!("未知天赋({})", talent_id),
                        };
                        page.talents.push((name, level));
                    }
                }
                info.talents_pages.push(page);
            }
            out.push(info);
        }
        for entry in player_result_dicts(data) {
            let unique_id = match entry.find("unique_id") {
                Some(value) if !value.is_none() => py_str(value),
                _ => String::new(),
            };
            let pid = entry.find("pid").and_then(Value::as_int);
            let known = if unique_id.is_empty() {
                pid.is_some_and(|pid| covered_pids.contains(&pid))
            } else {
                out.iter().any(|player| player.unique_id == unique_id)
            };
            let unit_type = entry.find("utype").and_then(Value::as_int).unwrap_or(0);
            if known || !matches!(unit_type, 1 | 2) {
                continue;
            }
            let player_name = match entry.find("player_name") {
                Some(value) => py_str(value),
                None => "未知".to_string(),
            };
            out.push(PlayerGeniusInfo {
                unique_id,
                player_name,
                unit_type,
                talents_pages: Vec::new(),
            });
        }
        Ok(out)
    }
}

/// Iterates the dict entries of `all_player_result`, skipping malformed items.
fn player_result_dicts(data: &Dict) -> impl Iterator<Item = &Dict> {
    data.find("all_player_result")
        .and_then(Value::as_list)
        .into_iter()
        .flatten()
        .filter_map(Value::as_dict)
}

/// A dictionary entry that is present and not None, like dict.get(key) is not None.
fn optional<'a>(dict: &'a Dict, key: &str) -> Option<&'a Value> {
    match dict.find(key) {
        Some(value) if !value.is_none() => Some(value),
        _ => None,
    }
}

fn folder_name(path: &Path) -> String {
    match path.file_name() {
        Some(name) => path_to_utf8(Path::new(name)),
        None => String::new(),
    }
}

/// The body of get_date_time, with the error text the original produces.
fn parse_game_save_time(save_time: &str, parts: &[String]) -> Result<(String, String), String> {
    if parts.len() != 6 {
        return Err(format!("Unexpected format: {}", save_time));
    }
    let month = parse_python_int(&parts[1])?;
    let day = parse_python_int(&parts[2])?;
    let date_str = format!("{}月{}日", month, day);
    // Hour, minute and second keep their leading zeros, exactly like the original.
    let time_str = format!("{}-{}-{}", parts[3], parts[4], parts[5]);
    Ok((date_str, time_str))
}

/// Python's int(text): surrounding whitespace, an optional sign, digits only.
fn parse_python_int(text: &str) -> Result<i64, String> {
    let Some((negative, digits)) = parse_signed_digits(text) else {
        return Err(format!(
            "invalid literal for int() with base 10: '{}'",
            text
        ));
    };
    let mut value: i64 = 0;
    for byte in digits.bytes() {
        value = value
            .saturating_mul(10)
            .saturating_add(i64::from(byte - b'0'));
    }
    Ok(if negative { -value } else { value })
}

/// Every directory under root that holds a game_info.txt, in filesystem order.
///
/// Replays live in `<video>/<account>/<hash>/game_info.txt`. Callers may pass
/// either the account folder or the video folder: direct children win, and when
/// none contain a replay, one nested account level is scanned.
pub fn find_replay_folders(root: &Path) -> Vec<PathBuf> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(_) => return Vec::new(),
    };
    let child_dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    let direct: Vec<PathBuf> = child_dirs
        .iter()
        .filter(|path| path.join(GAME_INFO).exists())
        .cloned()
        .collect();
    if !direct.is_empty() {
        return direct;
    }
    let mut nested = Vec::new();
    for account in child_dirs {
        // Account folders are numeric ids; this avoids scanning arbitrary trees
        // when the caller accidentally points at a large directory.
        let is_account = account
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_digit()));
        if !is_account {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&account) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && path.join(GAME_INFO).exists() {
                nested.push(path);
            }
        }
    }
    nested
}

/// Parse every replay folder, turning failures into an ERROR entry.
pub fn parse_all_replays(root: &Path) -> Vec<ReplayInfo> {
    let folders = find_replay_folders(root);
    parse_replay_folders_with_scoped_pool(&folders)
}

/// Parse an already discovered, ordered list of replay folders.
///
/// The GUI discovers paths once so it can associate every result with the
/// original folder; sharing this routine keeps its parsing and logging
/// semantics identical to the CLI without a second directory walk.
pub fn parse_replay_folders(folders: &[PathBuf]) -> Vec<ReplayInfo> {
    parse_replay_folders_with_pool(folders, false)
}

/// Parses with a bounded dedicated pool instead of the global rayon pool so
/// interactive GUI frames keep CPU headroom during a full-directory refresh.
pub fn parse_replay_folders_background(folders: &[PathBuf]) -> Vec<ReplayInfo> {
    parse_replay_folders_with_pool(folders, true)
}

fn parse_replay_folders_with_scoped_pool(folders: &[PathBuf]) -> Vec<ReplayInfo> {
    parse_replay_folders_with_pool(folders, true)
}

fn parse_replay_folders_with_pool(folders: &[PathBuf], scoped: bool) -> Vec<ReplayInfo> {
    if folders.is_empty() {
        return Vec::new();
    }
    if scoped && folders.len() > 1 {
        let workers = parse_worker_count();
        if let Ok(pool) = rayon::ThreadPoolBuilder::new()
            .num_threads(workers)
            .thread_name(|index| format!("idv-parse-{index}"))
            .build()
        {
            return pool.install(|| parse_replay_folders_parallel(folders));
        }
    }
    parse_replay_folders_parallel(folders)
}

fn parse_replay_folders_parallel(folders: &[PathBuf]) -> Vec<ReplayInfo> {
    // Each replay is an independent pickle read plus a handful of lookups, so
    // the work spreads cleanly across cores. Results and log lines are collected
    // per folder and replayed in directory order afterward, which keeps stdout
    // and the log file byte-identical to a sequential run.
    let parsed: Vec<(ReplayInfo, Vec<(crate::log::LogLevel, String)>)> = folders
        .par_iter()
        .map(|folder| parse_one_replay(folder))
        .collect();

    let mut results = Vec::with_capacity(parsed.len());
    for (info, messages) in parsed {
        for (level, line) in messages {
            emit_captured(level, &line);
        }
        results.push(info);
    }
    results
}

fn parse_worker_count() -> usize {
    let explicit = std::env::var("RAYON_NUM_THREADS")
        .ok()
        .and_then(|text| text.parse::<usize>().ok())
        .filter(|count| *count > 0);
    if let Some(count) = explicit {
        return count;
    }
    let workers = std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(1);
    // Parsing is dominated by tiny reads and lookup work. Five workers avoid
    // waking all eight SMT lanes while hiding the longest file in each batch.
    workers.min(5).max(1)
}

fn parse_one_replay(folder: &Path) -> (ReplayInfo, Vec<(crate::log::LogLevel, String)>) {
    capture_start();
    let info = match parse_replay_info(folder) {
        Ok(info) => info,
        Err(error) => {
            let info = ReplayInfo {
                folder_name: folder_name(folder),
                mode_name: "ERROR".to_string(),
                escape_count: -1,
                display_line: format!("ERROR: {}", error),
                ..ReplayInfo::default()
            };
            log_error(&format!("Failed to parse {}: {}", info.folder_name, error));
            info
        }
    };
    (info, capture_take())
}

fn parse_replay_info(folder: &Path) -> ReplayResult<ReplayInfo> {
    let mut parser = ReplayParser::from_discovered(folder.to_path_buf());
    parser.parse_game_info()?;
    parser.get_all_info()
}

/// Total size of every regular file below the folder, in bytes.
pub fn calculate_folder_size(folder: &Path) -> u64 {
    let mut total: u64 = 0;
    let mut stack = vec![folder.to_path_buf()];
    while let Some(current) = stack.pop() {
        let entries = match std::fs::read_dir(&current) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            // DirEntry metadata comes from the directory enumeration on
            // Windows, while fs::metadata opens another handle for every file.
            match entry.metadata() {
                Ok(meta) if meta.is_dir() => stack.push(path),
                Ok(meta) if meta.is_file() => total = total.saturating_add(meta.len()),
                _ => {}
            }
        }
    }
    total
}

/// The replay timestamp in seconds since the epoch, or None when unavailable.
pub fn get_timestamp_from_folder(folder: &Path) -> Option<f64> {
    let info_path = folder.join(GAME_INFO);
    if !info_path.exists() {
        return None;
    }
    match read_save_time(&info_path) {
        Some((year, month, day, hour, minute, second)) => {
            local_to_unix_seconds(year, month, day, hour, minute, second).map(|value| value as f64)
        }
        None => None,
    }
}

/// Read and validate the six save time fields of a game_info.txt.
fn read_save_time(info_path: &Path) -> Option<(i64, i64, i64, i64, i64, i64)> {
    let data = match unpickle_file(info_path) {
        Ok(data) => data,
        Err(error) => {
            log_debug(&format!(
                "Failed to extract timestamp from {}: {}",
                path_to_utf8(info_path),
                error
            ));
            return None;
        }
    };
    let save_time = data
        .as_dict()?
        .find("game_save_time")
        .and_then(Value::as_str)?;
    if save_time.is_empty() {
        return None;
    }
    let parts = split(save_time, '_');
    if parts.len() != 6 {
        return None;
    }
    let mut values = [0i64; 6];
    for (slot, piece) in values.iter_mut().zip(parts.iter()) {
        *slot = parse_python_int(piece).ok()?;
    }
    Some((
        values[0], values[1], values[2], values[3], values[4], values[5],
    ))
}

/// Build the empty vmap structure with its six sections.
pub fn default_vmap_data() -> Value {
    let mut data = Dict::with_capacity(6);
    for key in VMAP_KEYS {
        data.set_str(key, Value::from_dict(Dict::new()));
    }
    Value::from_dict(data)
}

const VMAP_KEYS: [&str; 6] = [
    "saved",
    "cached",
    "last_cached",
    "delete",
    "hide_saved",
    "hide_cached",
];

/// Record one imported replay in vmap.txt, creating or updating the file.
pub fn update_vmap(root: &Path, hash_value: &str, folder: &Path) {
    let vmap_path = root.join("vmap.txt");
    let mut vmap_data = default_vmap_data();
    if vmap_path.exists() {
        match unpickle_file(&vmap_path) {
            Ok(loaded) => {
                if loaded.is_dict() {
                    vmap_data = loaded;
                } else {
                    log_warning(
                        "vmap.txt has unexpected format, will be overwritten with default.",
                    );
                }
            }
            Err(error) => {
                log_error(&format!(
                    "Failed to load existing vmap.txt: {}, will create new.",
                    error
                ));
            }
        }
    }

    if let Value::Dict(shared) = &mut vmap_data {
        let root_dict = Rc::make_mut(shared);
        for key in VMAP_KEYS {
            match root_dict.find(key) {
                Some(value) if value.is_dict() => {}
                _ => root_dict.set_str(key, Value::from_dict(Dict::new())),
            }
        }
    }

    let timestamp = get_timestamp_from_folder(folder).unwrap_or_else(unix_now_seconds);
    let size = calculate_folder_size(folder);

    let mut entry_dict = Dict::with_capacity(2);
    entry_dict.set_str("timestamp", Value::Float(timestamp));
    entry_dict.set_str("file size", Value::Float(size as f64));
    let entry = Value::from_dict(entry_dict);

    if let Value::Dict(shared) = &mut vmap_data {
        let root_dict = Rc::make_mut(shared);
        for section in ["saved", "cached"] {
            if let Some(Value::Dict(section_dict)) = root_dict.find_mut(section) {
                Rc::make_mut(section_dict).set_str(hash_value, entry.clone());
            }
        }
    }

    match pickle_to_file(&vmap_path, &vmap_data, VMAP_PROTOCOL) {
        Ok(()) => log_info(&format!("Updated vmap.txt for {}", hash_value)),
        Err(error) => log_error(&format!("Failed to write vmap.txt: {}", error)),
    }
}

/// The stored integer field of a dict, or the fallback.
pub fn int_field(dict: &Dict, key: &str, fallback: i64) -> i64 {
    match dict.find(key) {
        Some(value) if value.is_number_like() => value.as_int_or(fallback),
        _ => fallback,
    }
}

/// The stored string field of a dict, or the fallback.
pub fn string_field(dict: &Dict, key: &str, fallback: &str) -> String {
    match dict.find(key).and_then(Value::as_str) {
        Some(text) => text.to_string(),
        None => fallback.to_string(),
    }
}

fn unix_now_seconds() -> f64 {
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(duration) => duration.as_secs_f64(),
        Err(_) => 0.0,
    }
}

/// Leap year test for the Gregorian calendar.
fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// datetime.datetime(...) rejects the same field ranges, so mirror them.
fn valid_civil(year: i64, month: i64, day: i64, hour: i64, minute: i64, second: i64) -> bool {
    (1..=9999).contains(&year)
        && (1..=12).contains(&month)
        && day >= 1
        && day <= days_in_month(year, month)
        && (0..=23).contains(&hour)
        && (0..=59).contains(&minute)
        && (0..=59).contains(&second)
}

/// Howard Hinnant's days-to-civil and civil-to-days conversions, used by the
/// non-Windows fallback that has no local time support in std.
#[cfg(not(windows))]
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_index = (month + 9) % 12;
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(windows)]
use crate::sys_time::{
    FiletimeParts, SystemTimeParts, SystemTimeToFileTime, TzSpecificLocalTimeToSystemTime,
};

/// Convert a local wall clock reading to seconds since the Unix epoch, the way
/// datetime.timestamp() does for a naive datetime.
#[cfg(windows)]
fn local_to_unix_seconds(
    year: i64,
    month: i64,
    day: i64,
    hour: i64,
    minute: i64,
    second: i64,
) -> Option<i64> {
    if !valid_civil(year, month, day, hour, minute, second) {
        return None;
    }
    let local = SystemTimeParts {
        year: year as u16,
        month: month as u16,
        day_of_week: 0,
        day: day as u16,
        hour: hour as u16,
        minute: minute as u16,
        second: second as u16,
        milliseconds: 0,
    };
    let mut utc = local;
    // SAFETY: both pointers reference initialised SYSTEMTIME sized values and a
    // null time zone asks for the current local zone.
    let converted = unsafe { TzSpecificLocalTimeToSystemTime(std::ptr::null(), &local, &mut utc) };
    if converted == 0 {
        return None;
    }
    let mut filetime = FiletimeParts { low: 0, high: 0 };
    // SAFETY: filetime points at a valid FILETIME destination.
    let ok = unsafe { SystemTimeToFileTime(&utc, &mut filetime) };
    if ok == 0 {
        return None;
    }
    let ticks = (u64::from(filetime.high) << 32) | u64::from(filetime.low);
    Some((ticks / 10_000_000) as i64 - 11_644_473_600)
}

/// Non-Windows fallback: std has no local time, so treat the reading as UTC.
#[cfg(not(windows))]
fn local_to_unix_seconds(
    year: i64,
    month: i64,
    day: i64,
    hour: i64,
    minute: i64,
    second: i64,
) -> Option<i64> {
    if !valid_civil(year, month, day, hour, minute, second) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + hour * 3600 + minute * 60 + second)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parser_from_value(data: Value) -> ReplayParser {
        ReplayParser {
            folder_path: PathBuf::from("replay"),
            game_data: Some(data),
        }
    }

    fn sample_game_data() -> Value {
        let mut info = Dict::new();
        info.set_str("match_type", Value::Int(2));
        info.set_str("scene_id_copy", Value::Int(11));
        info.set_str("game_save_time", Value::from_str("2025_11_23_16_05_09"));

        let mut escaped = Dict::new();
        escaped.set_str("utype", Value::Int(2));
        escaped.set_str("res_type", Value::Int(5));
        let mut hunter = Dict::new();
        hunter.set_str("utype", Value::Int(1));
        hunter.set_str("res_type", Value::Int(5));
        info.set_str(
            "all_player_result",
            Value::from_list(vec![Value::from_dict(escaped), Value::from_dict(hunter)]),
        );
        Value::from_dict(info)
    }

    #[test]
    fn bot_hunter_without_genius_data_is_still_listed() {
        // AI-controlled hunters have no `genius_data` entry and their
        // `unique_id` is missing; they must still show up in the player list.
        let mut data = Dict::new();
        let mut survivor = Dict::new();
        survivor.set_str("pid", Value::Int(87));
        survivor.set_str("utype", Value::Int(2));
        survivor.set_str("player_name", Value::from_str("C3DF"));
        survivor.set_str("unique_id", Value::from_str("306779587"));
        let mut hunter = Dict::new();
        hunter.set_str("pid", Value::Int(66));
        hunter.set_str("utype", Value::Int(1));
        hunter.set_str("player_name", Value::from_str("夏涵俊杰"));
        hunter.set_str("unique_id", Value::None);
        data.set_str(
            "all_player_result",
            Value::from_list(vec![Value::from_dict(hunter), Value::from_dict(survivor)]),
        );
        let mut genius_entry = Dict::new();
        genius_entry.set_str("pid", Value::Int(87));
        genius_entry.set_str("unit_type", Value::Int(2));
        let mut genius_data = Dict::new();
        genius_data.set_str("306779587", Value::from_dict(genius_entry));
        data.set_str("genius_data", Value::from_dict(genius_data));

        let parser = parser_from_value(Value::from_dict(data));
        let players = parser.get_players_genius().unwrap();
        assert_eq!(players.len(), 2, "bot hunter must be appended once");
        assert_eq!(players[0].unique_id, "306779587");
        assert_eq!(players[0].unit_type, 2);
        let bot = &players[1];
        assert_eq!(bot.unique_id, "");
        assert_eq!(bot.player_name, "夏涵俊杰");
        assert_eq!(bot.unit_type, 1);
        assert!(bot.talents_pages.is_empty());
    }

    #[test]
    fn escape_count_only_counts_survivors() {
        let parser = parser_from_value(sample_game_data());
        assert_eq!(parser.get_escape_count().unwrap(), 1);
    }

    #[test]
    fn date_time_strips_month_and_day_zeros() {
        let parser = parser_from_value(sample_game_data());
        let (date, time) = parser.get_date_time().unwrap();
        assert_eq!(date, "11月23日");
        assert_eq!(time, "16-05-09");
    }

    #[test]
    fn unknown_mode_falls_back_to_the_id() {
        let mut data = Dict::new();
        data.set_str("match_type", Value::Int(10));
        let parser = parser_from_value(Value::from_dict(data));
        assert_eq!(parser.get_mode_name().unwrap(), "模式10");
    }

    #[test]
    fn missing_map_raises_the_key_error_text() {
        let parser = parser_from_value(Value::from_dict(Dict::new()));
        let error = parser.get_map_name().unwrap_err();
        assert_eq!(
            error.message,
            "\"Neither 'scene_id' nor 'scene_id_copy' found in game_data.\""
        );
    }

    #[test]
    fn bad_save_time_reports_the_original_message() {
        let mut data = Dict::new();
        data.set_str("game_save_time", Value::from_str("2025_11"));
        let parser = parser_from_value(Value::from_dict(data));
        let error = parser.get_date_time().unwrap_err();
        assert_eq!(
            error.message,
            "Failed to parse game_save_time '2025_11': Unexpected format: 2025_11"
        );
    }

    #[test]
    fn vmap_default_has_six_sections() {
        let data = default_vmap_data();
        let dict = data.as_dict().expect("dict");
        assert_eq!(dict.len(), 6);
        for key in VMAP_KEYS {
            assert!(dict.find(key).is_some());
        }
    }

    #[test]
    fn python_int_matches_cpython() {
        assert_eq!(parse_python_int(" 12 ").unwrap(), 12);
        assert_eq!(parse_python_int("+7").unwrap(), 7);
        assert_eq!(parse_python_int("-3").unwrap(), -3);
        assert_eq!(parse_python_int("07").unwrap(), 7);
        assert!(parse_python_int("").is_err());
        assert!(parse_python_int("1.5").is_err());
    }

    #[test]
    fn finds_nested_account_replays() {
        let base = std::env::temp_dir().join(format!("idv_nested_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let direct = base.join("direct_replay");
        let nested = base.join("306779587").join("nested_replay");
        std::fs::create_dir_all(&direct).unwrap();
        std::fs::write(direct.join(GAME_INFO), b"").unwrap();
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join(GAME_INFO), b"").unwrap();

        assert_eq!(find_replay_folders(&base), vec![direct.clone()]);

        std::fs::remove_file(direct.join(GAME_INFO)).unwrap();
        assert_eq!(find_replay_folders(&base), vec![nested]);

        let _ = std::fs::remove_dir_all(&base);
    }
}
