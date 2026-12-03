//! The smallest etui app. Run it in kitty:
//!
//! ```text
//! cargo run -p etui-kitty --example hello
//! ```
//!
//! Quit with the button or Ctrl+Q.

fn main() -> std::io::Result<()> {
    let mut name = String::from("kitty");
    let mut count = 0;
    etui_kitty::run(move |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading("Hello from egui, in a terminal");
            ui.horizontal(|ui| {
                ui.label("Your terminal:");
                ui.text_edit_singleline(&mut name);
            });
            if ui.button(format!("Clicked {count} times")).clicked() {
                count += 1;
            }
            ui.label(format!("Hello, {name}!"));
            if ui.button("Quit").clicked() {
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            }
        });
    })
}
