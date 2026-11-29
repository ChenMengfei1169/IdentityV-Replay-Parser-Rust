//! Tiny logging facade with the same line format as the Python version:
//! "%(asctime)s - %(levelname)s - %(message)s".

use std::cell::RefCell;
use std::fs::File;
use std::io::Write;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Log levels, ordered like Python's logging module.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogLevel {
    Debug = 10,
    Info = 20,
    Warning = 30,
    Error = 40,
    Critical = 50,
}

impl LogLevel {
    pub fn name(self) -> &'static str {
        match self {
            LogLevel::Debug => "DEBUG",
            LogLevel::Info => "INFO",
            LogLevel::Warning => "WARNING",
            LogLevel::Error => "ERROR",
            LogLevel::Critical => "CRITICAL",
        }
    }

    fn from_rank(rank: u8) -> LogLevel {
        match rank {
            10 => LogLevel::Debug,
            20 => LogLevel::Info,
            30 => LogLevel::Warning,
            40 => LogLevel::Error,
            _ => LogLevel::Critical,
        }
    }
}

/// Python's logging default for a fresh root logger is WARNING.
static LEVEL: AtomicU8 = AtomicU8::new(30);
static SINK: Mutex<Option<File>> = Mutex::new(None);

thread_local! {
    /// When set, messages are buffered instead of written, so a worker thread
    /// can hand its log lines back to the caller to be emitted in order.
    static CAPTURE: RefCell<Option<Vec<(LogLevel, String)>>> = const { RefCell::new(None) };
}

/// Start buffering the log messages of the current thread.
pub fn capture_start() {
    CAPTURE.with(|capture| *capture.borrow_mut() = Some(Vec::new()));
}

/// Stop buffering and return the messages the current thread produced.
pub fn capture_take() -> Vec<(LogLevel, String)> {
    CAPTURE.with(|capture| capture.borrow_mut().take().unwrap_or_default())
}

pub fn set_log_level(level: LogLevel) {
    LEVEL.store(level as u8, Ordering::Relaxed);
}

pub fn log_level() -> LogLevel {
    LogLevel::from_rank(LEVEL.load(Ordering::Relaxed))
}

pub fn is_enabled(level: LogLevel) -> bool {
    (level as u8) >= LEVEL.load(Ordering::Relaxed)
}

/// Mirror messages into the file at the given path, truncated first; a failure
/// to open reports false and leaves logging pointed at stderr.
pub fn open_log_file(path: &std::path::Path) -> bool {
    close_log_file();
    match File::create(path) {
        Ok(file) => {
            *SINK.lock().unwrap_or_else(|e| e.into_inner()) = Some(file);
            true
        }
        Err(_) => false,
    }
}

pub fn close_log_file() {
    let mut guard = SINK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(mut file) = guard.take() {
        let _ = file.flush();
    }
}

/// Python asctime with milliseconds: YYYY-MM-DD HH:MM:SS,mmm in local time.
pub fn log_timestamp() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let (year, month, day, hour, minute, second) = local_time(now.as_secs() as i64);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02},{:03}",
        year,
        month,
        day,
        hour,
        minute,
        second,
        now.subsec_millis()
    )
}

pub fn log_message(level: LogLevel, message: &str) {
    if !is_enabled(level) {
        return;
    }
    let line = format!("{} - {} - {}", log_timestamp(), level.name(), message);

    let captured = CAPTURE.with(|capture| {
        let mut slot = capture.borrow_mut();
        match slot.as_mut() {
            Some(messages) => {
                messages.push((level, line.clone()));
                true
            }
            None => false,
        }
    });
    if captured {
        return;
    }
    write_line(&line);
}

/// Write one already formatted line to the log file (when open) and to stderr.
fn write_line(line: &str) {
    {
        let mut guard = SINK.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(file) = guard.as_mut() {
            // Python's text-mode FileHandler writes CRLF on Windows and no BOM.
            let _ = file.write_all(line.as_bytes());
            let _ = file.write_all(b"\r\n");
            let _ = file.flush();
        }
    }

    // stderr is a text-mode stream under CPython on Windows: "\n" becomes CRLF.
    {
        let mut err = std::io::stderr();
        let _ = err.write_all(line.as_bytes());
        let _ = err.write_all(b"\r\n");
        let _ = err.flush();
    }
}

/// Emit a message captured earlier by the same thread, keeping the timestamp it
/// originally got so parallel parsing does not shuffle log lines in time.
pub fn emit_captured(level: LogLevel, line: &str) {
    if !is_enabled(level) {
        return;
    }
    write_line(line);
}

pub fn log_debug(message: &str) {
    log_message(LogLevel::Debug, message);
}

pub fn log_info(message: &str) {
    log_message(LogLevel::Info, message);
}

pub fn log_warning(message: &str) {
    log_message(LogLevel::Warning, message);
}

pub fn log_error(message: &str) {
    log_message(LogLevel::Error, message);
}

#[cfg(windows)]
#[repr(C)]
struct SystemTimeParts {
    year: u16,
    month: u16,
    day_of_week: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
    milliseconds: u16,
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetLocalTime(out: *mut SystemTimeParts);
}

/// Local wall clock as (year, month, day, hour, minute, second).
#[cfg(windows)]
fn local_time(_epoch_seconds: i64) -> (i32, u32, u32, u32, u32, u32) {
    let mut parts = SystemTimeParts {
        year: 0,
        month: 0,
        day_of_week: 0,
        day: 0,
        hour: 0,
        minute: 0,
        second: 0,
        milliseconds: 0,
    };
    // SAFETY: GetLocalTime writes exactly one SYSTEMTIME into a valid pointer.
    unsafe { GetLocalTime(&mut parts) };
    (
        i32::from(parts.year),
        u32::from(parts.month),
        u32::from(parts.day),
        u32::from(parts.hour),
        u32::from(parts.minute),
        u32::from(parts.second),
    )
}

/// Fallback for non-Windows hosts: UTC, since std has no local time support.
#[cfg(not(windows))]
fn local_time(epoch_seconds: i64) -> (i32, u32, u32, u32, u32, u32) {
    let days = epoch_seconds.div_euclid(86_400);
    let seconds_of_day = epoch_seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    (
        year,
        month,
        day,
        (seconds_of_day / 3600) as u32,
        ((seconds_of_day % 3600) / 60) as u32,
        (seconds_of_day % 60) as u32,
    )
}

/// Howard Hinnant's days-to-civil conversion.
#[cfg(not(windows))]
fn civil_from_days(days: i64) -> (i32, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    ((year + if month <= 2 { 1 } else { 0 }) as i32, month, day)
}
