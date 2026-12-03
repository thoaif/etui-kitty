//! egui's own demo (`egui_demo_lib`), unmodified, in kitty:
//!
//! ```text
//! cargo run --release -p etui-kitty --example egui_demo
//! ```
//!
//! Quit with Ctrl+Q.

use etui_kitty::{App, RunOptions};

struct Demo(egui_demo_lib::DemoWindows);

impl App for Demo {
    fn setup(&mut self, ctx: &egui::Context) {
        // The demo's SVG images need a loader, as in any egui app.
        egui_extras::install_image_loaders(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui) {
        self.0.logic(ui.ctx());
        self.0.ui(ui);
    }
}

fn main() -> std::io::Result<()> {
    etui_kitty::run_app(RunOptions::from_env(), Demo(Default::default()), None)
}
