//! Background worker: every filesystem-heavy action runs off the UI thread and
//! reports back over a channel.

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;

use eframe::egui;

use crate::core::{
    PlayerGeniusInfo, ReplayInfo, ReplayParser, calculate_folder_size, find_replay_folders,
};
use crate::export::{
    export_replays_as_zips, import_zip, statistics_csv_text, statistics_json_text,
};

pub enum Job {
    Parse(PathBuf),
    Export {
        root: PathBuf,
        items: Vec<ReplayInfo>,
        out_dir: PathBuf,
        force: bool,
    },
    Import {
        root: PathBuf,
        zips: Vec<PathBuf>,
        force: bool,
    },
    Statistics {
        items: Vec<ReplayInfo>,
        path: PathBuf,
        json: bool,
    },
    Players(PathBuf),
}

pub enum Msg {
    Busy(Option<String>),
    Parsed(Vec<(PathBuf, ReplayInfo)>),
    /// Folder sizes keyed by the replay path, delivered after the list is visible.
    Sizes(Vec<(PathBuf, u64)>),
    Exported {
        ok: usize,
        failures: Vec<String>,
        dir: PathBuf,
    },
    Imported {
        ok: usize,
        failures: Vec<String>,
    },
    Statistics(String),
    Players(PathBuf, Vec<PlayerGeniusInfo>),
    PlayersFailed(PathBuf, String),
    Notice(String),
}

pub struct Worker {
    jobs: Sender<Job>,
    messages: Receiver<Msg>,
}

impl Worker {
    pub fn spawn(ctx: egui::Context) -> Worker {
        let (job_tx, job_rx) = channel::<Job>();
        let (msg_tx, msg_rx) = channel::<Msg>();
        thread::Builder::new()
            .name("idv-gui-worker".to_string())
            .spawn(move || {
                while let Ok(job) = job_rx.recv() {
                    run(job, &msg_tx, &ctx);
                }
            })
            .expect("cannot start the background worker");
        Worker {
            jobs: job_tx,
            messages: msg_rx,
        }
    }

    pub fn submit(&self, job: Job) {
        let _ = self.jobs.send(job);
    }

    pub fn poll(&self) -> Vec<Msg> {
        let mut out = Vec::new();
        while let Ok(message) = self.messages.try_recv() {
            out.push(message);
        }
        out
    }
}

fn send(tx: &Sender<Msg>, ctx: &egui::Context, message: Msg) {
    let _ = tx.send(message);
    ctx.request_repaint();
}

fn run(job: Job, tx: &Sender<Msg>, ctx: &egui::Context) {
    match job {
        Job::Parse(root) => {
            send(tx, ctx, Msg::Busy(Some("解析录像".to_string())));
            let folders = find_replay_folders(&root);
            let mut results = Vec::with_capacity(folders.len());
            for folder in &folders {
                let name = folder
                    .file_name()
                    .map(|name| name.to_string_lossy().to_string())
                    .unwrap_or_default();
                let info = match ReplayParser::new(folder).and_then(|mut parser| {
                    parser.parse_game_info()?;
                    parser.get_all_info()
                }) {
                    Ok(info) => info,
                    Err(error) => ReplayInfo {
                        folder_name: name,
                        mode_name: "ERROR".to_string(),
                        escape_count: -1,
                        display_line: format!("ERROR: {error}"),
                        ..ReplayInfo::default()
                    },
                };
                results.push(info);
            }
            let parsed: Vec<(PathBuf, ReplayInfo)> = folders.iter().cloned().zip(results).collect();
            send(tx, ctx, Msg::Parsed(parsed));
            // Measure folder sizes on a separate thread so the parse button is
            // available again as soon as the list has been shown.
            if !folders.is_empty() {
                let size_tx = tx.clone();
                let size_ctx = ctx.clone();
                let _ = thread::Builder::new()
                    .name("idv-size-worker".to_string())
                    .spawn(move || {
                        let sizes = folders
                            .into_iter()
                            .map(|folder| {
                                let size = calculate_folder_size(&folder);
                                (folder, size)
                            })
                            .collect();
                        send(&size_tx, &size_ctx, Msg::Sizes(sizes));
                    });
            }
            send(tx, ctx, Msg::Busy(None));
        }
        Job::Export {
            root,
            items,
            out_dir,
            force,
        } => {
            send(
                tx,
                ctx,
                Msg::Busy(Some(format!("导出 {} 个 ZIP", items.len()))),
            );
            let results = export_replays_as_zips(&items, &root, &out_dir, force);
            let mut ok = 0;
            let mut failures = Vec::new();
            for result in results {
                match result {
                    Ok(_) => ok += 1,
                    Err(message) => failures.push(message),
                }
            }
            send(
                tx,
                ctx,
                Msg::Exported {
                    ok,
                    failures,
                    dir: out_dir,
                },
            );
            send(tx, ctx, Msg::Busy(None));
        }
        Job::Import { root, zips, force } => {
            send(
                tx,
                ctx,
                Msg::Busy(Some(format!("导入 {} 个 ZIP", zips.len()))),
            );
            let mut ok = 0;
            let mut failures = Vec::new();
            for zip in &zips {
                match import_zip(zip, &root, force) {
                    Ok(_) => ok += 1,
                    Err(message) => failures.push(message),
                }
            }
            send(tx, ctx, Msg::Imported { ok, failures });
            send(tx, ctx, Msg::Busy(None));
        }
        Job::Statistics { items, path, json } => {
            send(tx, ctx, Msg::Busy(Some("导出统计".to_string())));
            let text = if json {
                statistics_json_text(&items)
            } else {
                statistics_csv_text(&items, true)
            };
            match std::fs::write(&path, text.as_bytes()) {
                Ok(()) => send(
                    tx,
                    ctx,
                    Msg::Statistics(format!(
                        "已导出 {} 条统计到 {}",
                        items.iter().filter(|item| !item.is_error()).count(),
                        path.display()
                    )),
                ),
                Err(error) => send(tx, ctx, Msg::Notice(format!("写入失败：{error}"))),
            }
            send(tx, ctx, Msg::Busy(None));
        }
        Job::Players(folder) => {
            let players = ReplayParser::new(&folder).and_then(|mut parser| {
                parser.parse_game_info()?;
                parser.get_players_genius()
            });
            match players {
                Ok(players) => send(tx, ctx, Msg::Players(folder, players)),
                Err(error) => send(
                    tx,
                    ctx,
                    Msg::PlayersFailed(folder, format!("读取玩家失败：{error}")),
                ),
            }
        }
    }
}
