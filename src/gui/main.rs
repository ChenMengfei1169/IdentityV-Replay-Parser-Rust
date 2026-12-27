//! GUI entry point.

use std::sync::{Arc, Mutex};

use eframe::egui;
use idv::gui::App;

#[cfg(feature = "mimalloc-allocator")]
#[global_allocator]
static GLOBAL_ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> eframe::Result<()> {
    let config = idv::gui::config::Config::load();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("第五人格录像解析器")
            .with_inner_size([config.width, config.height])
            .with_min_inner_size([880.0, 600.0])
            .with_resizable(true)
            .with_maximize_button(true),
        renderer: eframe::Renderer::Glow,
        centered: true,
        persist_window: false,
        ..Default::default()
    };
    eframe::run_native(
        "IdentityV_Replay_Parser_GUI",
        options,
        Box::new(|cc| Ok(Box::new(GuiApp::new(cc)))),
    )
}

/// eframe wrapper around the shared app state. One mutex guards it because
/// deferred viewport callbacks run in their own egui passes, independently of
/// the root window, and all windows need to see the same state.
struct GuiApp {
    app: Arc<Mutex<App>>,
}

impl GuiApp {
    fn new(cc: &eframe::CreationContext<'_>) -> GuiApp {
        GuiApp {
            app: App::new(cc).into_shared(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, App> {
        self.app.lock().unwrap_or_else(|poison| poison.into_inner())
    }
}

impl eframe::App for GuiApp {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let mut app = self.lock();
        if let Some(window) = frame.winit_window() {
            let size = window.inner_size().to_logical::<f32>(window.scale_factor());
            app.config.width = size.width;
            app.config.height = size.height;
        }
        app.ui(ui);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.lock().config.save();
    }
}
