//! Export, import and statistics helpers, ported from the CLI script.

use std::path::{Path, PathBuf};

use crate::core::{ReplayInfo, update_vmap};
use crate::log::log_warning;
use crate::text::{ascii_lower, contains, path_from_utf8, path_to_utf8, sanitize_file_name};
use rayon::prelude::*;

use crate::zip::{PreparedEntry, ZipReader, ZipWriter, list_tree_files, prepare_entry};

/// One parsed --filter key=value pair.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReplayFilter {
    pub key: String,
    pub value: String,
}

/// A malformed filter. The CLI only warns and keeps going.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FilterParseError {
    pub message: String,
}

/// Python's str.strip() for ASCII whitespace.
fn strip(text: &str) -> String {
    text.trim_matches(|c: char| matches!(c, ' ' | '\t' | '\n' | '\r' | '\u{c}' | '\u{b}'))
        .to_string()
}

fn json_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            _ => {
                if (ch as u32) < 0x20 {
                    out.push_str(&format!("\\u{:04x}", ch as u32));
                } else {
                    out.push(ch);
                }
            }
        }
    }
    out
}

fn csv_field(text: &str) -> String {
    let needs_quotes = text.contains([',', '"', '\n', '\r']);
    if !needs_quotes {
        return text.to_string();
    }
    let mut out = String::from("\"");
    for ch in text.chars() {
        if ch == '"' {
            out.push_str("\"\"");
        } else {
            out.push(ch);
        }
    }
    out.push('"');
    out
}

fn random_u64() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let state = std::collections::hash_map::RandomState::new();
    let mut hasher = state.build_hasher();
    hasher.write_u64(u64::from(std::process::id()));
    hasher.write_u64(0x9E37_79B9_7F4A_7C15);
    hasher.finish()
}

fn make_temp_dir() -> Result<PathBuf, String> {
    let base = std::env::temp_dir();
    for _ in 0..64 {
        let candidate = base.join(format!("idv_import_{:016x}", random_u64()));
        if std::fs::create_dir_all(&candidate).is_ok() {
            return Ok(candidate);
        }
    }
    Err("cannot create a temporary directory".to_string())
}

fn write_text_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    std::fs::write(path, bytes).map_err(|_| format!("cannot write {}", path_to_utf8(path)))
}

/// Parse one --filter value into a key/value pair.
pub fn parse_filter(text: &str) -> Result<ReplayFilter, FilterParseError> {
    match text.find('=') {
        None => Err(FilterParseError {
            message: format!("Ignoring invalid filter: {} (use key=value)", text),
        }),
        Some(separator) => Ok(ReplayFilter {
            key: ascii_lower(&strip(&text[..separator])),
            value: strip(&text[separator + 1..]),
        }),
    }
}

/// Python int() for the escape filter: optional sign, then digits.
fn parse_int(text: &str) -> Option<i64> {
    let trimmed = text.trim();
    let (negative, digits) = match trimmed.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, trimmed.strip_prefix('+').unwrap_or(trimmed)),
    };
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let mut value: i64 = 0;
    for byte in digits.bytes() {
        value = value.checked_mul(10)?.checked_add(i64::from(byte - b'0'))?;
    }
    Some(if negative { -value } else { value })
}

fn is_known_key(key: &str) -> bool {
    matches!(key, "mode" | "date" | "time" | "result" | "map")
}

fn field_of<'a>(replay: &'a ReplayInfo, key: &str) -> Option<&'a str> {
    match key {
        "mode" => Some(&replay.mode_name),
        "date" => Some(&replay.date_str),
        "time" => Some(&replay.time_str),
        "result" => Some(&replay.result_str),
        "map" => Some(&replay.map_name),
        _ => None,
    }
}

/// Apply every filter with Python all() semantics, warning once per bad filter.
pub fn filter_replays(replays: &[ReplayInfo], filters: &[ReplayFilter]) -> Vec<ReplayInfo> {
    let mut filtered: Vec<ReplayInfo> = replays.to_vec();
    for filter in filters {
        if filter.key == "escape" {
            let expected = match parse_int(&filter.value) {
                Some(value) => value,
                None => {
                    log_warning(&format!(
                        "Escape count must be integer, got {}",
                        filter.value
                    ));
                    continue;
                }
            };
            filtered.retain(|replay| replay.escape_count == expected);
            continue;
        }
        if !is_known_key(&filter.key) {
            log_warning(&format!("Unknown filter key: {}", filter.key));
            continue;
        }
        filtered.retain(|replay| match field_of(replay, &filter.key) {
            Some(member) => contains(member, &filter.value),
            None => false,
        });
    }
    filtered
}

/// Archive name of one replay.
pub fn make_zip_name(info: &ReplayInfo) -> String {
    let raw = format!(
        "{}({}-{}-{}-{}-{}).zip",
        info.folder_name,
        info.mode_name,
        info.date_str,
        info.time_str,
        info.result_str,
        info.map_name
    );
    sanitize_file_name(&raw)
}

fn zip_path_for(info: &ReplayInfo, output_dir: &Path) -> PathBuf {
    output_dir.join(path_from_utf8(&make_zip_name(info)))
}

/// Resolve replay folder names against the actual directory layout, which may
/// be `<root>/<hash>` or `<root>/<account>/<hash>`.
fn replay_folder_lookup(root_path: &Path) -> Vec<(String, PathBuf)> {
    crate::core::find_replay_folders(root_path)
        .into_iter()
        .filter_map(|path| {
            let name = path.file_name()?.to_string_lossy().to_string();
            Some((name, path))
        })
        .collect()
}

fn resolve_replay_folder(lookup: &[(String, PathBuf)], folder_name: &str) -> Option<PathBuf> {
    lookup
        .iter()
        .find(|(name, _)| name == folder_name)
        .map(|(_, path)| path.clone())
}

fn missing_folder_message(root_path: &Path, folder_name: &str) -> String {
    format!(
        "Folder not found: {}",
        path_to_utf8(&root_path.join(path_from_utf8(folder_name)))
    )
}

/// Write one replay folder as an archive below output_dir.
pub fn export_replay_as_zip(
    info: &ReplayInfo,
    root_path: &Path,
    output_dir: &Path,
    force: bool,
) -> Result<PathBuf, String> {
    let lookup = replay_folder_lookup(root_path);
    let folder_path = resolve_replay_folder(&lookup, &info.folder_name)
        .ok_or_else(|| missing_folder_message(root_path, &info.folder_name))?;
    let zip_path = zip_path_for(info, output_dir);
    if zip_path.exists() && !force {
        return Err(format!(
            "ZIP file already exists: {} (use --force to overwrite)",
            path_to_utf8(&zip_path)
        ));
    }
    let _ = std::fs::create_dir_all(output_dir);

    let mut writer = ZipWriter::create(zip_path.clone());
    writer
        .add_directory_tree(&folder_path, &format!("{}/", info.folder_name))
        .map_err(|error| error.to_string())?;
    writer.close().map_err(|error| error.to_string())?;
    Ok(zip_path)
}

/// Export one replay into an explicit archive path.
pub fn export_replay_to_zip_file(
    info: &ReplayInfo,
    root_path: &Path,
    zip_path: &Path,
    force: bool,
) -> Result<(), String> {
    let lookup = replay_folder_lookup(root_path);
    let folder_path = resolve_replay_folder(&lookup, &info.folder_name)
        .ok_or_else(|| missing_folder_message(root_path, &info.folder_name))?;
    if zip_path.exists() {
        if !force {
            return Err(format!(
                "ZIP file already exists: {} (use --force to overwrite)",
                path_to_utf8(zip_path)
            ));
        }
        let _ = std::fs::remove_file(zip_path);
    }
    if let Some(parent) = zip_path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut writer = ZipWriter::create(zip_path.to_path_buf());
    writer
        .add_directory_tree(&folder_path, &format!("{}/", info.folder_name))
        .map_err(|error| error.to_string())?;
    writer.close().map_err(|error| error.to_string())
}

/// Export many replays with one flat compression job list.
///
/// Compression dominates an export, so the work is spread over every file of
/// every replay at once instead of nesting a per-replay parallel loop inside an
/// outer one (which starves the pool on the last, largest archive). The archives
/// are still assembled and written one at a time, in the caller's order, so the
/// produced bytes and the caller-visible ordering do not change.
pub fn export_replays_as_zips(
    infos: &[ReplayInfo],
    root_path: &Path,
    output_dir: &Path,
    force: bool,
) -> Vec<Result<PathBuf, String>> {
    struct Job {
        replay: usize,
        name: String,
        path: PathBuf,
    }

    let mut failures: Vec<Option<String>> = vec![None; infos.len()];
    let mut archive_paths: Vec<PathBuf> = Vec::with_capacity(infos.len());
    let mut jobs: Vec<Job> = Vec::new();
    let lookup = replay_folder_lookup(root_path);

    for (index, info) in infos.iter().enumerate() {
        let folder_path = match resolve_replay_folder(&lookup, &info.folder_name) {
            Some(path) => path,
            None => {
                failures[index] = Some(missing_folder_message(root_path, &info.folder_name));
                archive_paths.push(PathBuf::new());
                continue;
            }
        };
        let zip_path = zip_path_for(info, output_dir);
        if zip_path.exists() && !force {
            failures[index] = Some(format!(
                "ZIP file already exists: {} (use --force to overwrite)",
                path_to_utf8(&zip_path)
            ));
            archive_paths.push(zip_path);
            continue;
        }
        let _ = std::fs::create_dir_all(output_dir);
        let files = list_tree_files(&folder_path, &format!("{}/", info.folder_name));
        for (name, path) in &files {
            jobs.push(Job {
                replay: index,
                name: name.clone(),
                path: path.clone(),
            });
        }
        archive_paths.push(zip_path);
    }

    let prepared: Vec<Result<PreparedEntry, String>> = jobs
        .par_iter()
        .map(|job| prepare_entry(job.name.clone(), &job.path).map_err(|error| error.to_string()))
        .collect();

    // Hand each member back to its archive, preserving per-replay and in-replay
    // order.
    let mut per_replay: Vec<Vec<PreparedEntry>> = infos.iter().map(|_| Vec::new()).collect();
    for (job, entry) in jobs.iter().zip(prepared) {
        match entry {
            Ok(entry) => per_replay[job.replay].push(entry),
            Err(message) => {
                if failures[job.replay].is_none() {
                    failures[job.replay] = Some(message);
                }
            }
        }
    }

    let mut results: Vec<Result<PathBuf, String>> = Vec::with_capacity(infos.len());
    for index in 0..infos.len() {
        if let Some(message) = failures[index].take() {
            results.push(Err(message));
            continue;
        }
        let zip_path = archive_paths[index].clone();
        let members = std::mem::take(&mut per_replay[index]);
        let mut writer = ZipWriter::create(zip_path.clone());
        writer.add_prepared(&members);
        results.push(
            writer
                .close()
                .map(|()| zip_path.clone())
                .map_err(|error| error.to_string()),
        );
    }
    results
}

/// The hash prefix of a hash(...).zip file name.
pub fn hash_from_zip_name(file_name: &str) -> Result<String, String> {
    let path = path_from_utf8(file_name);
    let stem = match path.file_stem() {
        Some(stem) => path_to_utf8(Path::new(stem)),
        None => String::new(),
    };
    let open = stem.find('(');
    let close = stem.find(')');
    if open.is_none() || close.is_none() {
        return Err(format!(
            "ZIP filename not in expected format: {}",
            file_name
        ));
    }
    let hash_part = &stem[..open.unwrap()];
    if hash_part.is_empty() {
        return Err(format!("Hash part empty in filename: {}", file_name));
    }
    Ok(hash_part.to_string())
}

struct TempGuard {
    path: PathBuf,
}

impl Drop for TempGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Extract hash(...).zip back below root_path, then refresh vmap.txt.
pub fn import_zip(zip_path: &Path, root_path: &Path, force: bool) -> Result<String, String> {
    let file_name = match zip_path.file_name() {
        Some(name) => path_to_utf8(Path::new(name)),
        None => String::new(),
    };
    let hash_part = hash_from_zip_name(&file_name)?;
    let target_folder = root_path.join(path_from_utf8(&hash_part));

    if target_folder.exists() {
        if !force {
            return Err(format!(
                "Target folder already exists: {} (use --force to overwrite)",
                path_to_utf8(&target_folder)
            ));
        }
        std::fs::remove_dir_all(&target_folder)
            .map_err(|_| format!("cannot remove {}", path_to_utf8(&target_folder)))?;
    }

    let temp_dir = make_temp_dir()?;
    let _guard = TempGuard {
        path: temp_dir.clone(),
    };

    let reader = ZipReader::open(zip_path).map_err(|error| error.to_string())?;
    reader
        .extract_to(&temp_dir)
        .map_err(|error| error.to_string())?;

    let mut items: Vec<PathBuf> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&temp_dir) {
        for entry in entries.flatten() {
            items.push(entry.path());
        }
    }
    if items.len() == 1 && items[0].is_dir() {
        let _ = std::fs::create_dir_all(root_path);
        if std::fs::rename(&items[0], &target_folder).is_err() {
            copy_tree(&items[0], &target_folder)?;
        }
    } else {
        let _ = std::fs::create_dir_all(&target_folder);
        for item in &items {
            let name = match item.file_name() {
                Some(name) => name.to_os_string(),
                None => continue,
            };
            let destination = target_folder.join(name);
            if destination.exists() {
                if destination.is_dir() {
                    let _ = std::fs::remove_dir_all(&destination);
                } else {
                    let _ = std::fs::remove_file(&destination);
                }
            }
            if std::fs::rename(item, &destination).is_err() {
                copy_tree(item, &destination)?;
            }
        }
    }

    update_vmap(root_path, &hash_part, &target_folder);
    Ok(hash_part)
}

fn copy_tree(source: &Path, destination: &Path) -> Result<(), String> {
    if source.is_dir() {
        std::fs::create_dir_all(destination)
            .map_err(|_| format!("cannot move {}", path_to_utf8(source)))?;
        if let Ok(entries) = std::fs::read_dir(source) {
            for entry in entries.flatten() {
                copy_tree(&entry.path(), &destination.join(entry.file_name()))?;
            }
        }
        return Ok(());
    }
    std::fs::copy(source, destination).map_err(|_| {
        format!(
            "cannot move {} to {}",
            path_to_utf8(source),
            path_to_utf8(destination)
        )
    })?;
    Ok(())
}

/// Which serialization export_statistics writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatisticsFormat {
    Csv,
    Json,
}

/// Write replays.csv or replays.json.
pub fn export_statistics(
    replays: &[ReplayInfo],
    output_path: &Path,
    format: StatisticsFormat,
) -> Result<(), String> {
    match format {
        StatisticsFormat::Csv => {
            write_text_file(output_path, statistics_csv_text(replays, true).as_bytes())
        }
        StatisticsFormat::Json => {
            write_text_file(output_path, statistics_json_text(replays).as_bytes())
        }
    }
}

/// json.dump(indent=2, ensure_ascii=False) on a Windows text-mode stream: CRLF
/// everywhere and no trailing newline.
pub fn statistics_json_text(replays: &[ReplayInfo]) -> String {
    const NEWLINE: &str = "\r\n";
    let mut out = String::from("[");
    out.push_str(NEWLINE);
    let mut first = true;
    for replay in replays {
        if replay.is_error() {
            continue;
        }
        if !first {
            out.push(',');
            out.push_str(NEWLINE);
        }
        first = false;
        out.push_str("  {");
        out.push_str(NEWLINE);
        for (key, value) in [
            ("folder_name", &replay.folder_name),
            ("mode", &replay.mode_name),
            ("date", &replay.date_str),
            ("time", &replay.time_str),
            ("result", &replay.result_str),
            ("map", &replay.map_name),
        ] {
            out.push_str(&format!("    \"{}\": \"{}\",", key, json_escape(value)));
            out.push_str(NEWLINE);
        }
        out.push_str(&format!("    \"escape_count\": {}", replay.escape_count));
        out.push_str(NEWLINE);
        out.push_str("  }");
    }
    out.push_str(NEWLINE);
    out.push(']');
    out
}

/// utf-8-sig CSV with CRLF rows.
pub fn statistics_csv_text(replays: &[ReplayInfo], bom: bool) -> String {
    let mut out = String::new();
    if bom {
        out.push('\u{feff}');
    }
    out.push_str(&csv_field("文件夹哈希"));
    out.push(',');
    out.push_str(&csv_field("游戏模式"));
    out.push(',');
    out.push_str(&csv_field("日期"));
    out.push(',');
    out.push_str(&csv_field("时间"));
    out.push(',');
    out.push_str(&csv_field("结果"));
    out.push(',');
    out.push_str(&csv_field("地图"));
    out.push(',');
    out.push_str(&csv_field("逃生人数"));
    out.push_str("\r\n");
    for replay in replays {
        if replay.is_error() {
            continue;
        }
        out.push_str(&csv_field(&replay.folder_name));
        out.push(',');
        out.push_str(&csv_field(&replay.mode_name));
        out.push(',');
        out.push_str(&csv_field(&replay.date_str));
        out.push(',');
        out.push_str(&csv_field(&replay.time_str));
        out.push(',');
        out.push_str(&csv_field(&replay.result_str));
        out.push(',');
        out.push_str(&csv_field(&replay.map_name));
        out.push(',');
        out.push_str(&replay.escape_count.to_string());
        out.push_str("\r\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_split_on_the_first_equals_sign() {
        let filter = parse_filter(" Map = 军工厂=x ").unwrap();
        assert_eq!(filter.key, "map");
        assert_eq!(filter.value, "军工厂=x");
        assert!(parse_filter("bogus").is_err());
    }

    #[test]
    fn zip_names_are_sanitized() {
        let info = ReplayInfo {
            folder_name: "abc".to_string(),
            mode_name: "匹配模式".to_string(),
            date_str: "11月1日".to_string(),
            time_str: "16-07-05".to_string(),
            result_str: "0跑".to_string(),
            map_name: "红教堂".to_string(),
            ..ReplayInfo::default()
        };
        assert_eq!(
            make_zip_name(&info),
            "abc(匹配模式-11月1日-16-07-05-0跑-红教堂).zip"
        );
    }

    #[test]
    fn hash_comes_from_the_file_stem() {
        assert_eq!(hash_from_zip_name("306779587(a).zip").unwrap(), "306779587");
        assert!(hash_from_zip_name("306779587.zip").is_err());
        assert!(hash_from_zip_name("(a).zip").is_err());
    }

    #[test]
    fn csv_starts_with_a_bom_and_uses_crlf() {
        let text = statistics_csv_text(&[], true);
        assert!(text.starts_with('\u{feff}'));
        assert!(text.ends_with("\r\n"));
    }

    #[test]
    fn json_has_no_trailing_newline() {
        let info = ReplayInfo {
            folder_name: "abc".to_string(),
            mode_name: "m".to_string(),
            date_str: "d".to_string(),
            time_str: "t".to_string(),
            result_str: "r".to_string(),
            map_name: "x".to_string(),
            escape_count: 2,
            display_line: String::new(),
        };
        let text = statistics_json_text(&[info]);
        assert!(text.starts_with("[\r\n  {\r\n"));
        assert!(text.ends_with("\r\n]"));
    }
}
