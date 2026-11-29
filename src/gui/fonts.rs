//! Chinese-capable font setup.
//!
//! egui ships Latin-only fonts, so the GUI borrows the Windows system fonts at
//! startup instead of embedding a 20 MB CJK face into the binary.

use std::path::Path;

use eframe::egui::epaint::text::{FontInsert, FontPriority, InsertFontFamily};
use eframe::egui::{self, FontData, FontFamily};

const CJK_CANDIDATES: [&str; 4] = ["msyh.ttc", "simhei.ttf", "Deng.ttf", "simsun.ttc"];
const MONO_CANDIDATES: [&str; 3] = ["consola.ttf", "CascadiaMono.ttf", "lucon.ttf"];

fn read_first(names: &[&str]) -> Option<Vec<u8>> {
    let windows = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".to_string());
    for name in names {
        let path = Path::new(&windows).join("Fonts").join(name);
        if let Ok(bytes) = std::fs::read(&path) {
            return Some(bytes);
        }
    }
    None
}

pub fn install(ctx: &egui::Context) {
    if let Some(bytes) = read_first(&CJK_CANDIDATES) {
        let families = vec![
            InsertFontFamily {
                family: FontFamily::Proportional,
                priority: FontPriority::Highest,
            },
            InsertFontFamily {
                family: FontFamily::Monospace,
                priority: FontPriority::Lowest,
            },
        ];
        ctx.add_font(FontInsert::new(
            "cjk-ui",
            FontData::from_owned(bytes),
            families,
        ));
    }
    if let Some(bytes) = read_first(&MONO_CANDIDATES) {
        let families = vec![InsertFontFamily {
            family: FontFamily::Monospace,
            priority: FontPriority::Highest,
        }];
        ctx.add_font(FontInsert::new(
            "ui-mono",
            FontData::from_owned(bytes),
            families,
        ));
    }
}
