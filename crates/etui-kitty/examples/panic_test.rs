//! Panics inside the UI callback on frame `PANIC_FRAME` (default 5), to check the terminal
//! is restored on panic. `PANIC_FRAME=2` with `ETUI_TRANSPORT=direct` on a large window
//! panics while the multi-piece first frame is still being written.

#[path = "demo/demo_app.rs"]
mod demo_app;

fn main() -> std::io::Result<()> {
    let n: u32 = std::env::var("PANIC_FRAME")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(5);
    let mut app = demo_app::DemoApp::default();
    let mut frame = 0;
    etui_kitty::run(move |ui| {
        frame += 1;
        if frame == n {
            panic!("panic_test: deliberate panic on frame {n}");
        }
        app.ui(ui);
    })
}
