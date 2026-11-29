//! GUI entry point.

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
        Box::new(|cc| Ok(Box::new(GuiApp(App::new(cc))))),
    )
}

struct GuiApp(App);

impl eframe::App for GuiApp {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        if let Some(window) = frame.winit_window() {
            let size = window.inner_size().to_logical::<f32>(window.scale_factor());
            self.0.config.width = size.width;
            self.0.config.height = size.height;
        }
        self.0.ui(ui);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.0.config.save();
    }
}
