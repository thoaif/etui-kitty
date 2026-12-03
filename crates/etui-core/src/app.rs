//! What [`run_app`](crate::run_app) drives: an egui UI plus optional hooks. A plain
//! `FnMut(&mut egui::Ui)` closure is an `App` too, which is how `run_ui` works.

use std::time::Duration;

use crate::driver::Geometry;

pub trait App {
    /// Once, before the first pass (fonts, styles).
    fn setup(&mut self, _ctx: &egui::Context) {}
    /// The terminal geometry: once before the first pass and after every reconfigure.
    fn geometry(&mut self, _geom: &Geometry) {}
    /// One pass of the interface.
    fn ui(&mut self, ui: &mut egui::Ui);
    /// An extra lower bound between passes (e.g. a playback frame rate), on top of
    /// `RunOptions::max_fps`. Asked after every pass.
    fn frame_interval(&self) -> Option<Duration> {
        None
    }
}

impl<F: FnMut(&mut egui::Ui)> App for F {
    fn ui(&mut self, ui: &mut egui::Ui) {
        self(ui)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn takes_app(_: impl App) {}

    #[test]
    fn run_ui_closure_is_an_app() {
        let mut n = 0;
        takes_app(|ui: &mut egui::Ui| {
            ui.label("x");
            n += 1;
        });
        struct Paced;
        impl App for Paced {
            fn ui(&mut self, _: &mut egui::Ui) {}
            fn frame_interval(&self) -> Option<Duration> {
                Some(Duration::from_millis(33))
            }
        }
        assert_eq!(Paced.frame_interval(), Some(Duration::from_millis(33)));
        takes_app(Paced);
    }
}
