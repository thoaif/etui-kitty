//! Shared terminal core: tty session, probe, input parsing and translation, and the
//! event-driven driver that runs an egui UI against a pluggable `Renderer`.

pub mod app;
pub mod driver;
pub mod input;
pub mod platform;
pub mod probe;
pub mod signals;
pub mod tty;
pub mod writer;

pub use app::App;
pub use driver::{
    EncodeStats, Geometry, RenderStats, Renderer, RunOptions, ScaleFn, run_app, run_ui,
};
