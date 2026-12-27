//! Export, import and statistics helpers, ported from the CLI script.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::sync_channel;
use std::thread;

use crate::core::{ReplayInfo, update_vmap};
use crate::log::log_warning;
use crate::text::{
    ascii_lower, contains, parse_signed_digits, path_from_utf8, path_to_utf8, sanitize_file_name,
};
use rayon::prelude::*;

use crate::zip::{
    MAX_LEVEL, MIN_LEVEL, PreparedEntry, ZipReader, ZipWriter, list_tree_files, prepare_entry,
};

/// Number of completed members queued before back-pressure pauses workers.
const EXPORT_PIPELINE_DEPTH: usize = 64;

struct ExportJob {
    replay: usize,
    name: String,
    path: PathBuf,
}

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

fn push_json_escape(out: &mut String, text: &str) {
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
                    use std::fmt::Write as _;
                    let _ = write!(out, "\\u{:04x}", ch as u32);
                } else {
                    out.push(ch);
                }
            }
        }
    }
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
    let (negative, digits) = parse_signed_digits(text)?;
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
/// be `<root>/<hash>` or `<root>/<account>/<hash>`. Build this once per export:
/// walking the account tree again for every archive dominated small exports
/// and caused avoidable filesystem calls.
fn replay_folder_lookup(root_path: &Path) -> HashMap<String, PathBuf> {
    let mut lookup = HashMap::new();
    for path in crate::core::find_replay_folders(root_path) {
        let Some(name) = path.file_name() else {
            continue;
        };
        lookup
            .entry(name.to_string_lossy().into_owned())
            .or_insert(path);
    }
    lookup
}

fn resolve_replay_folder(lookup: &HashMap<String, PathBuf>, folder_name: &str) -> Option<PathBuf> {
    lookup.get(folder_name).cloned()
}

fn missing_folder_message(root_path: &Path, folder_name: &str) -> String {
    format!(
        "Folder not found: {}",
        path_to_utf8(&root_path.join(path_from_utf8(folder_name)))
    )
}

fn zip_exists_message(zip_path: &Path) -> String {
    format!(
        "ZIP file already exists: {} (use --force to overwrite)",
        path_to_utf8(zip_path)
    )
}

/// Validates the level and looks up the replay folder inside `root_path`.
fn resolve_export_source(
    info: &ReplayInfo,
    root_path: &Path,
    level: u32,
) -> Result<PathBuf, String> {
    validate_export_level(level)?;
    let lookup = replay_folder_lookup(root_path);
    resolve_replay_folder(&lookup, &info.folder_name)
        .ok_or_else(|| missing_folder_message(root_path, &info.folder_name))
}

/// Creates a fresh archive at `zip_path` holding the replay folder's tree.
fn write_replay_archive(
    info: &ReplayInfo,
    folder_path: &Path,
    zip_path: &Path,
    level: u32,
) -> Result<(), String> {
    let mut writer =
        ZipWriter::create(zip_path.to_path_buf()).map_err(|error| error.to_string())?;
    writer
        .add_directory_tree(folder_path, &format!("{}/", info.folder_name), level)
        .map_err(|error| error.to_string())?;
    writer.close().map_err(|error| error.to_string())
}

/// Write one replay folder as an archive below output_dir.
pub fn export_replay_as_zip(
    info: &ReplayInfo,
    root_path: &Path,
    output_dir: &Path,
    force: bool,
    level: u32,
) -> Result<PathBuf, String> {
    let folder_path = resolve_export_source(info, root_path, level)?;
    let zip_path = zip_path_for(info, output_dir);
    if zip_path.exists() && !force {
        return Err(zip_exists_message(&zip_path));
    }
    let _ = std::fs::create_dir_all(output_dir);
    write_replay_archive(info, &folder_path, &zip_path, level)?;
    Ok(zip_path)
}

/// Export one replay into an explicit archive path.
pub fn export_replay_to_zip_file(
    info: &ReplayInfo,
    root_path: &Path,
    zip_path: &Path,
    force: bool,
    level: u32,
) -> Result<(), String> {
    let folder_path = resolve_export_source(info, root_path, level)?;
    if zip_path.exists() {
        if !force {
            return Err(zip_exists_message(zip_path));
        }
        let _ = std::fs::remove_file(zip_path);
    }
    if let Some(parent) = zip_path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    write_replay_archive(info, &folder_path, zip_path, level)
}

/// Export many replays through a bounded compression/write pipeline.
///
/// File order is flattened first so archive member order remains deterministic.
/// Compression runs on all workers while this thread writes each member as soon
/// as every earlier member is ready, releasing its compressed buffer immediately.
pub fn export_replays_as_zips(
    infos: &[ReplayInfo],
    root_path: &Path,
    output_dir: &Path,
    force: bool,
    level: u32,
) -> Vec<Result<PathBuf, String>> {
    if let Err(message) = validate_export_level(level) {
        return infos.iter().map(|_| Err(message.clone())).collect();
    }
    let mut failures: Vec<Option<String>> = vec![None; infos.len()];
    let mut archive_paths: Vec<PathBuf> = Vec::with_capacity(infos.len());
    let mut jobs: Vec<ExportJob> = Vec::new();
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
            failures[index] = Some(zip_exists_message(&zip_path));
            archive_paths.push(zip_path);
            continue;
        }
        let _ = std::fs::create_dir_all(output_dir);
        let files = list_tree_files(&folder_path, &format!("{}/", info.folder_name));
        for (name, path) in files {
            jobs.push(ExportJob {
                replay: index,
                name,
                path,
            });
        }
        archive_paths.push(zip_path);
    }

    let (sender, receiver) =
        sync_channel::<(usize, Result<PreparedEntry, String>)>(EXPORT_PIPELINE_DEPTH);
    let job_count = jobs.len();
    let replay_by_job: Vec<usize> = jobs.iter().map(|job| job.replay).collect();
    let jobs = Arc::new(jobs);
    let worker_jobs = Arc::clone(&jobs);
    let worker = thread::Builder::new()
        .name("idv-zip-compressor".to_string())
        .spawn(move || {
            worker_jobs
                .par_iter()
                .enumerate()
                .for_each_with(sender, |sender, (index, job)| {
                    let result = (
                        index,
                        prepare_entry(job.name.clone(), &job.path, level)
                            .map_err(|error| error.to_string()),
                    );
                    // Stop compressing once the writer has gone away.
                    if sender.send(result).is_err() {
                        return;
                    }
                });
        })
        .expect("cannot start compression worker");

    let mut results: Vec<Option<Result<PathBuf, String>>> = vec![None; infos.len()];
    let mut current: Option<(usize, PathBuf, ZipWriter)> = None;
    let files_per_replay = jobs
        .iter()
        .fold(vec![0usize; infos.len()], |mut counts, job| {
            counts[job.replay] += 1;
            counts
        });
    let mut next_job = 0usize;
    let mut ready: BTreeMap<usize, Result<PreparedEntry, String>> = BTreeMap::new();
    let mut pipeline_failed = false;
    let mut local_failure = false;

    while next_job < job_count && !pipeline_failed {
        while !ready.contains_key(&next_job) {
            match receiver.recv() {
                Ok((index, entry)) => {
                    ready.insert(index, entry);
                }
                Err(_) => {
                    pipeline_failed = true;
                    break;
                }
            }
        }
        while let Some(entry) = ready.remove(&next_job) {
            let replay = replay_by_job[next_job];
            next_job += 1;
            if failures[replay].is_some() {
                local_failure = true;
                continue;
            }
            if current
                .as_ref()
                .is_some_and(|(owner, _, _)| *owner != replay)
            {
                finish_archive(&mut current, &mut results);
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(message) => {
                    failures[replay] = Some(message);
                    local_failure = true;
                    if current
                        .as_ref()
                        .is_some_and(|(owner, _, _)| *owner == replay)
                    {
                        if let Some((_, _, writer)) = current.take() {
                            drop(writer);
                            results[replay] = Some(Err(failures[replay]
                                .clone()
                                .unwrap_or_else(|| "export was not completed".to_string())));
                        }
                    }
                    continue;
                }
            };
            if current.is_none() {
                let zip_path = archive_paths[replay].clone();
                match ZipWriter::create(zip_path.clone()) {
                    Ok(writer) => current = Some((replay, zip_path, writer)),
                    Err(error) => {
                        failures[replay] = Some(error.to_string());
                        local_failure = true;
                        continue;
                    }
                }
            }
            if let Some((_, _, writer)) = current.as_mut()
                && let Err(error) = writer.add_prepared_entry(entry)
            {
                failures[replay] = Some(error.to_string());
                local_failure = true;
                if let Some((_, _, writer)) = current.take() {
                    drop(writer);
                }
            }
        }
    }

    drop(receiver);
    let worker_ok = worker.join().is_ok();
    finish_archive(&mut current, &mut results);
    let pipeline_failed =
        pipeline_failed || !worker_ok || (results.iter().any(Option::is_none) && !local_failure);

    for index in 0..infos.len() {
        if results[index].is_some() {
            continue;
        }
        if let Some(message) = failures[index].clone() {
            results[index] = Some(Err(message));
            continue;
        }
        if pipeline_failed && files_per_replay[index] > 0 {
            results[index] = Some(Err("export was not completed".to_string()));
            continue;
        }
        let zip_path = archive_paths[index].clone();
        results[index] = Some(match ZipWriter::create(zip_path.clone()) {
            Ok(mut writer) => writer
                .close()
                .map(|()| zip_path)
                .map_err(|error| error.to_string()),
            Err(error) => Err(error.to_string()),
        });
    }
    results
        .into_iter()
        .map(|result| result.unwrap_or_else(|| Err("export was not completed".to_string())))
        .collect()
}

fn finish_archive(
    current: &mut Option<(usize, PathBuf, ZipWriter)>,
    results: &mut [Option<Result<PathBuf, String>>],
) {
    let Some((index, path, mut writer)) = current.take() else {
        return;
    };
    results[index] = Some(
        writer
            .close()
            .map(|()| path)
            .map_err(|error| error.to_string()),
    );
}

fn validate_export_level(level: u32) -> Result<(), String> {
    if (MIN_LEVEL..=MAX_LEVEL).contains(&level) {
        Ok(())
    } else {
        Err(format!(
            "compression level must be between {MIN_LEVEL} and {MAX_LEVEL}"
        ))
    }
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
            out.push_str("    \"");
            out.push_str(key);
            out.push_str("\": \"");
            push_json_escape(&mut out, value);
            out.push_str("\",");
            out.push_str(NEWLINE);
        }
        out.push_str("    \"escape_count\": ");
        out.push_str(&replay.escape_count.to_string());
        out.push_str(NEWLINE);
        out.push_str("  }");
    }
    out.push_str(NEWLINE);
    out.push(']');
    out
}

/// Appends one CSV record, quoting fields as needed, ending with CRLF.
fn push_csv_row(out: &mut String, fields: &[&str]) {
    for (index, field) in fields.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str(&csv_field(field));
    }
    out.push_str("\r\n");
}

/// utf-8-sig CSV with CRLF rows.
pub fn statistics_csv_text(replays: &[ReplayInfo], bom: bool) -> String {
    let mut out = String::new();
    if bom {
        out.push('\u{feff}');
    }
    push_csv_row(
        &mut out,
        &[
            "文件夹哈希",
            "游戏模式",
            "日期",
            "时间",
            "结果",
            "地图",
            "逃生人数",
        ],
    );
    for replay in replays {
        if replay.is_error() {
            continue;
        }
        let escapes = replay.escape_count.to_string();
        push_csv_row(
            &mut out,
            &[
                &replay.folder_name,
                &replay.mode_name,
                &replay.date_str,
                &replay.time_str,
                &replay.result_str,
                &replay.map_name,
                &escapes,
            ],
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn replay_info(folder: &str) -> ReplayInfo {
        ReplayInfo {
            folder_name: folder.to_string(),
            mode_name: "m".to_string(),
            date_str: "d".to_string(),
            time_str: "t".to_string(),
            result_str: "r".to_string(),
            map_name: "x".to_string(),
            ..ReplayInfo::default()
        }
    }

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

    #[test]
    fn batch_export_resolves_one_nested_account_layout() {
        let base = std::env::temp_dir().join(format!("idv_batch_export_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let account = base.join("306779587");
        let first = account.join("first_hash");
        let second = account.join("second_hash");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        std::fs::write(first.join("game_info.txt"), b"not parsed here").unwrap();
        std::fs::write(first.join("part.bin"), b"first").unwrap();
        std::fs::write(second.join("game_info.txt"), b"not parsed here").unwrap();
        std::fs::write(second.join("part.bin"), b"second").unwrap();

        let infos = [replay_info("first_hash"), replay_info("second_hash")];
        let output = base.join("out");
        let results =
            export_replays_as_zips(&infos, &base, &output, true, crate::zip::DEFAULT_LEVEL);
        assert_eq!(results.len(), 2);

        for (info, result) in infos.iter().zip(results) {
            let zip_path = result.expect("batch export");
            let reader = ZipReader::open(&zip_path).expect("read archive");
            assert!(
                reader
                    .find(&format!("{}/game_info.txt", info.folder_name))
                    .is_some()
            );
            assert!(
                reader
                    .find(&format!("{}/part.bin", info.folder_name))
                    .is_some()
            );
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn one_failed_member_does_not_discard_other_archives() {
        let base =
            std::env::temp_dir().join(format!("idv_batch_partial_failure_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let account = base.join("306779587");
        for name in ["first_hash", "second_hash", "third_hash"] {
            let folder = account.join(name);
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join("game_info.txt"), b"not parsed here").unwrap();
            std::fs::write(folder.join("part.bin"), name.as_bytes()).unwrap();
        }

        let infos: Vec<ReplayInfo> = ["first_hash", "second_hash", "third_hash"]
            .into_iter()
            .map(replay_info)
            .collect();

        let output = base.join("out");
        let mut results =
            export_replays_as_zips(&infos, &base, &output, true, crate::zip::DEFAULT_LEVEL);
        assert!(results.iter().all(Result::is_ok));

        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;

            let second_member = account.join("second_hash").join("part.bin");
            let lock = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&second_member)
                .unwrap();
            results =
                export_replays_as_zips(&infos, &base, &output, true, crate::zip::DEFAULT_LEVEL);
            assert!(results[1].is_err());
            assert!(results[0].is_ok());
            assert!(results[2].is_ok());
            drop(lock);
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn folder_containing_only_metadata_still_publishes_archive() {
        let base =
            std::env::temp_dir().join(format!("idv_batch_empty_replay_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let empty = base.join("empty_hash");
        std::fs::create_dir_all(&empty).unwrap();
        std::fs::write(empty.join("game_info.txt"), b"not parsed here").unwrap();
        let info = replay_info("empty_hash");
        let results = export_replays_as_zips(
            &[info],
            &base,
            &base.join("out"),
            true,
            crate::zip::DEFAULT_LEVEL,
        );
        let zip_path = results[0].as_ref().expect("empty replay archive");
        let reader = ZipReader::open(zip_path).unwrap();
        assert!(reader.find("empty_hash/game_info.txt").is_some());
        let _ = std::fs::remove_dir_all(&base);
    }
}
