//! `config.json` next to the executable, mirroring the Python GUI's behavior.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

#[derive(Clone, Debug)]
pub struct Config {
    pub root: String,
    pub export_dir: String,
    pub overwrite: bool,
    pub compression_level: u32,
    pub width: f32,
    pub height: f32,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            root: String::new(),
            export_dir: String::new(),
            overwrite: false,
            compression_level: crate::zip::DEFAULT_LEVEL,
            width: 1000.0,
            height: 720.0,
        }
    }
}

/// Directory holding the running executable, or the current directory.
pub fn base_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn config_path() -> PathBuf {
    base_dir().join("config.json")
}

impl Config {
    fn apply_value(&mut self, value: &Value) {
        if let Some(root) = value
            .get("root")
            .or_else(|| value.get("root_path"))
            .and_then(Value::as_str)
        {
            self.root = root.to_string();
        }
        if let Some(export) = value
            .get("export")
            .or_else(|| value.get("export_path"))
            .and_then(Value::as_str)
        {
            self.export_dir = export.to_string();
        }
        if let Some(overwrite) = value.get("overwrite").and_then(Value::as_bool) {
            self.overwrite = overwrite;
        }
        if let Some(level) = value.get("compression_level").and_then(Value::as_u64) {
            let level = level as u32;
            if (crate::zip::MIN_LEVEL..=crate::zip::MAX_LEVEL).contains(&level) {
                self.compression_level = level;
            }
        }
        if let Some(width) = value
            .get("width")
            .or_else(|| value.get("window_width"))
            .and_then(Value::as_f64)
        {
            self.width = (width as f32).clamp(880.0, 4000.0);
        }
        if let Some(height) = value
            .get("height")
            .or_else(|| value.get("window_height"))
            .and_then(Value::as_f64)
        {
            self.height = (height as f32).clamp(600.0, 3000.0);
        }
    }

    pub fn load() -> Config {
        let mut config = Config::default();
        let Ok(text) = std::fs::read_to_string(config_path()) else {
            return config;
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            return config;
        };
        config.apply_value(&value);
        config
    }

    pub fn save(&self) {
        let body = json!({
            "root": self.root,
            "export": self.export_dir,
            "overwrite": self.overwrite,
            "compression_level": self.compression_level,
            "width": self.width.round() as i64,
            "height": self.height.round() as i64,
        });
        if let Ok(text) = serde_json::to_string_pretty(&body) {
            let _ = std::fs::write(config_path(), text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Config {
        let value = serde_json::from_str::<Value>(text).unwrap();
        let mut config = Config::default();
        config.apply_value(&value);
        config
    }

    #[test]
    fn legacy_path_keys_are_still_readable() {
        let config = parse(r#"{"root_path":"C:\\video","export_path":"D:\\zips"}"#);
        assert_eq!(config.root, r"C:\video");
        assert_eq!(config.export_dir, r"D:\zips");
    }

    #[test]
    fn current_path_keys_win_when_both_are_present() {
        let config = parse(
            r#"{"root":"new","root_path":"old","export":"new-zips","export_path":"old-zips"}"#,
        );
        assert_eq!(config.root, "new");
        assert_eq!(config.export_dir, "new-zips");
    }

    #[test]
    fn compression_level_is_clamped_to_the_supported_range() {
        let config = parse(r#"{"compression_level":99}"#);
        assert_eq!(config.compression_level, crate::zip::DEFAULT_LEVEL);
    }
}
