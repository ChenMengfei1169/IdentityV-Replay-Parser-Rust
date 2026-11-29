//! Native desktop UI (egui / eframe).
//!
//! This is a Rust replacement for the upstream Tkinter window: pick the replay
//! root, parse every folder, inspect one match, export or import ZIP archives
//! and write CSV / JSON statistics. The parsing and archive code is the same
//! `idv` library the CLI uses, so results stay byte-identical.

mod app;
pub mod config;
mod fonts;
mod jobs;

pub use app::App;
