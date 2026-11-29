//! `config.json` next to the executable, mirroring the Python GUI's behavior.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

#[derive(Clone, Debug)]
pub struct Config {
    pub root: String,
    pub export_dir: String,
    pub overwrite: bool,
    pub width: f32,
    pub height: f32,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            root: String::new(),
            export_dir: String::new(),
            overwrite: false,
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
    pub fn load() -> Config {
        let mut config = Config::default();
        let Ok(text) = std::fs::read_to_string(config_path()) else {
            return config;
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            return config;
        };
        if let Some(root) = value.get("root_path").and_then(Value::as_str) {
            config.root = root.to_string();
        }
        if let Some(export) = value.get("export_path").and_then(Value::as_str) {
            config.export_dir = export.to_string();
        }
        if let Some(overwrite) = value.get("overwrite").and_then(Value::as_bool) {
            config.overwrite = overwrite;
        }
        if let Some(width) = value.get("window_width").and_then(Value::as_f64) {
            config.width = (width as f32).clamp(880.0, 4000.0);
        }
        if let Some(height) = value.get("window_height").and_then(Value::as_f64) {
            config.height = (height as f32).clamp(600.0, 3000.0);
        }
        config
    }

    pub fn save(&self) {
        let body = json!({
            "root_path": self.root,
            "export_path": self.export_dir,
            "overwrite": self.overwrite,
            "window_width": self.width.round() as i64,
            "window_height": self.height.round() as i64,
        });
        if let Ok(text) = serde_json::to_string_pretty(&body) {
            let _ = std::fs::write(config_path(), text);
        }
    }
}
