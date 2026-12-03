use egui::{Key, ViewportCommand};

#[derive(PartialEq, Clone, Copy)]
pub enum Size {
    Small,
    Medium,
    Large,
}
#[derive(PartialEq, Clone, Copy, Debug)]
pub enum Theme {
    Dark,
    Light,
    System,
}

pub struct DemoApp {
    pub count: i64,
    pub enabled: bool,
    pub size: Size,
    pub volume: f32,
    pub name: String,
    pub theme: Theme,
    pub notes: String,
    pub selected: Option<usize>,
    pub about_open: bool,
}
impl Default for DemoApp {
    fn default() -> Self {
        Self {
            count: 0,
            enabled: true,
            size: Size::Medium,
            volume: 50.0,
            name: String::new(),
            theme: Theme::Dark,
            notes: String::new(),
            selected: None,
            about_open: false,
        }
    }
}
impl DemoApp {
    pub fn ui(&mut self, ui: &mut egui::Ui) {
        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading("etui demo");
            ui.horizontal(|ui| {
                if ui.button("-").clicked() {
                    self.count -= 1;
                }
                ui.label(format!("Count: {}", self.count));
                if ui.button("+").clicked() {
                    self.count += 1;
                }
                if ui.button("Reset").clicked() {
                    self.count = 0;
                }
            });
            ui.checkbox(&mut self.enabled, "Enabled");
            ui.horizontal(|ui| {
                ui.radio_value(&mut self.size, Size::Small, "Small");
                ui.radio_value(&mut self.size, Size::Medium, "Medium");
                ui.radio_value(&mut self.size, Size::Large, "Large");
            });
            ui.add(egui::Slider::new(&mut self.volume, 0.0..=100.0).text("Volume"));
            ui.add(egui::ProgressBar::new(self.volume / 100.0));
            ui.horizontal(|ui| {
                ui.label("Name:");
                ui.add(egui::TextEdit::singleline(&mut self.name));
                ui.label(format!("Hello, {}!", self.name));
            });
            egui::CollapsingHeader::new("Advanced")
                .default_open(false)
                .show(ui, |ui| {
                    egui::ComboBox::from_label("Theme")
                        .selected_text(format!("{:?}", self.theme))
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut self.theme, Theme::Dark, "Dark");
                            ui.selectable_value(&mut self.theme, Theme::Light, "Light");
                            ui.selectable_value(&mut self.theme, Theme::System, "System");
                        });
                    ui.label("Notes");
                    ui.add(egui::TextEdit::multiline(&mut self.notes).desired_rows(3));
                });
            ui.separator();
            let row_h = ui.spacing().interact_size.y + ui.spacing().item_spacing.y;
            egui::ScrollArea::vertical()
                .max_height(row_h * 8.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    for i in 1..=40 {
                        if ui
                            .selectable_label(self.selected == Some(i), format!("Item {i}"))
                            .clicked()
                        {
                            self.selected = Some(i);
                        }
                    }
                });
            match self.selected {
                Some(k) => ui.label(format!("Selected: Item {k}")),
                None => ui.label("Selected: none"),
            };
            ui.horizontal(|ui| {
                if ui.button("About…").clicked() {
                    self.about_open = !self.about_open;
                }
                if ui.button("Quit").clicked() {
                    ui.ctx().send_viewport_cmd(ViewportCommand::Close);
                }
            });
        });
        egui::Window::new("About")
            .open(&mut self.about_open)
            .show(ui.ctx(), |ui| {
                ui.label("etui demo: egui in a terminal.");
                ui.label("Drag this window by its title bar.");
            });
        let ctx = ui.ctx().clone();
        let editing = ctx.text_edit_focused();
        let quit = ctx.input(|i| {
            (i.modifiers.command && i.key_pressed(Key::Q))
                || (!editing && i.events.iter().any(|e| matches!(e, egui::Event::Copy)))
        });
        if quit {
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }
    }
}
