//! Background worker: every filesystem-heavy action runs off the UI thread and
//! reports back over a channel.

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;

use eframe::egui;
use rayon::prelude::*;

use crate::core::{
    PlayerGeniusInfo, ReplayInfo, ReplayParser, calculate_folder_size, find_replay_folders,
    parse_replay_folders_background,
};
use crate::export::{
    export_replays_as_zips, import_zip, statistics_csv_text, statistics_json_text,
};
use crate::gui::maps::{self, MapCache, MapStyle};

pub enum Job {
    Parse(PathBuf),
    Export {
        root: PathBuf,
        items: Vec<ReplayInfo>,
        out_dir: PathBuf,
        force: bool,
        compression_level: u32,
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
    /// Decode every battle snapshot shard of one replay.
    BattleLog(PathBuf),
    /// Decode and upload the map floors / radar picture in the background so
    /// switching floors in the analysis window never waits for a PNG decode.
    MapPrefetch {
        map_name: String,
        keys: Vec<(MapStyle, usize)>,
    },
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
    /// Decoded battle log for the analysis window.
    BattleLog(PathBuf, std::sync::Arc<crate::battle_log::BattleLog>),
    BattleLogFailed(PathBuf, String),
    /// One prefetched map floor / radar picture, already uploaded as a texture.
    MapCache(MapCache),
    Notice(String),
}

pub struct Worker {
    jobs: Sender<Job>,
    /// Separate queue/thread for map texture prefetch: decoding the map for a
    /// freshly opened analysis window must not wait behind (or block) the
    /// battle snapshot decode, and vice versa.
    prefetch: Sender<Job>,
    messages: Receiver<Msg>,
}

impl Worker {
    pub fn spawn(ctx: egui::Context) -> Worker {
        let (job_tx, job_rx) = channel::<Job>();
        let (prefetch_tx, prefetch_rx) = channel::<Job>();
        let (msg_tx, msg_rx) = channel::<Msg>();
        spawn_worker_thread(
            "idv-gui-worker",
            job_rx,
            msg_tx.clone(),
            ctx.clone(),
            "cannot start the background worker",
        );
        spawn_worker_thread(
            "idv-map-prefetch",
            prefetch_rx,
            msg_tx,
            ctx,
            "cannot start the map prefetch worker",
        );
        Worker {
            jobs: job_tx,
            prefetch: prefetch_tx,
            messages: msg_rx,
        }
    }

    pub fn submit(&self, job: Job) {
        if matches!(job, Job::MapPrefetch { .. }) {
            let _ = self.prefetch.send(job);
        } else {
            let _ = self.jobs.send(job);
        }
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

/// Starts a low-priority thread that runs queued jobs until the queue closes.
fn spawn_worker_thread(
    name: &str,
    jobs: Receiver<Job>,
    messages: Sender<Msg>,
    ctx: egui::Context,
    panic_message: &str,
) {
    let thread_name = name.to_string();
    thread::Builder::new()
        .name(thread_name)
        .spawn(move || {
            crate::thread_priority::lower_background_priority();
            while let Ok(job) = jobs.recv() {
                run(job, &messages, &ctx);
            }
        })
        .expect(panic_message);
}

/// Splits job results into the success count and the failure messages.
fn tally<T>(results: impl IntoIterator<Item = Result<T, String>>) -> (usize, Vec<String>) {
    let mut ok = 0;
    let mut failures = Vec::new();
    for result in results {
        match result {
            Ok(_) => ok += 1,
            Err(message) => failures.push(message),
        }
    }
    (ok, failures)
}

fn run(job: Job, tx: &Sender<Msg>, ctx: &egui::Context) {
    match job {
        Job::Parse(root) => {
            send(tx, ctx, Msg::Busy(Some("解析录像".to_string())));
            let folders = find_replay_folders(&root);
            // Reuse the CLI's ordered parallel parser instead of reparsing the
            // list serially on the worker thread.
            let results = parse_replay_folders_background(&folders);
            let parsed: Vec<(PathBuf, ReplayInfo)> = folders.into_iter().zip(results).collect();
            let folders: Vec<PathBuf> = parsed.iter().map(|(folder, _)| folder.clone()).collect();
            send(tx, ctx, Msg::Parsed(parsed));
            // Measure folder sizes on a separate thread so the parse button is
            // available again as soon as the list has been shown.
            if !folders.is_empty() {
                let size_tx = tx.clone();
                let size_ctx = ctx.clone();
                let _ = thread::Builder::new()
                    .name("idv-size-worker".to_string())
                    .spawn(move || {
                        crate::thread_priority::lower_background_priority();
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
            compression_level,
        } => {
            send(
                tx,
                ctx,
                Msg::Busy(Some(format!("导出 {} 个 ZIP", items.len()))),
            );
            let results = export_replays_as_zips(&items, &root, &out_dir, force, compression_level);
            let (ok, failures) = tally(results);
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
            let (ok, failures) = tally(zips.iter().map(|zip| import_zip(zip, &root, force)));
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
        Job::BattleLog(folder) => match crate::battle_log::read_battle_log_shared(&folder) {
            Ok(log) => send(tx, ctx, Msg::BattleLog(folder, log)),
            Err(error) => send(
                tx,
                ctx,
                Msg::BattleLogFailed(folder, format!("解析快照失败：{error}")),
            ),
        },
        Job::MapPrefetch { map_name, keys } => {
            // Decode every missing floor/radar picture and convert it to an
            // egui pixel image in parallel, then upload each texture and hand
            // the ready cache entry to the UI. Preparing in parallel also
            // overlaps the RGB->RGBA and premultiply passes across floors
            // instead of paying them one after another on this thread.
            let decoded: Vec<((MapStyle, usize), Result<maps::PreparedMap, String>)> = keys
                .into_par_iter()
                .map(|(style, floor)| {
                    let result =
                        maps::picture_selected(&map_name, style, floor).map(maps::prepare_picture);
                    ((style, floor), result)
                })
                .collect();
            for ((style, floor), result) in decoded {
                let key = (map_name.clone(), style, floor);
                let cache = maps::upload_prepared(ctx, key, result);
                send(tx, ctx, Msg::MapCache(cache));
            }
        }
    }
}
