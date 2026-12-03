//! A small fixed UI that exercises the common widgets. `scripts/scenario-demo.sh` drives it
//! in kitty, and `render_png` renders the same UI headlessly as the reference image.

mod demo_app;

fn main() -> std::io::Result<()> {
    let mut app = demo_app::DemoApp::default();
    etui_kitty::run(move |ui| app.ui(ui))
}
