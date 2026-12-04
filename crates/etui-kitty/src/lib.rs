//! Runs egui apps in the kitty terminal. It rasterises each pass on the CPU, compares
//! cell-aligned tiles with their last hashes, and sends the tiles that changed with the
//! kitty graphics protocol.
//!
//! [`run`] takes the same `FnMut(&mut egui::Ui)` closure an egui app is made of and runs it
//! in the terminal until the app closes its viewport (Ctrl+Q by default):
//!
//! ```no_run
//! fn main() -> std::io::Result<()> {
//!     let mut count = 0;
//!     etui_kitty::run(move |ui| {
//!         egui::CentralPanel::default().show(ui, |ui| {
//!             if ui.button(format!("Clicked {count} times")).clicked() {
//!                 count += 1;
//!             }
//!         });
//!     })
//! }
//! ```
//!
//! [`run_app`] takes an [`App`] instead, for apps that need a setup hook, the terminal
//! geometry, or their own frame rate.

pub mod canvas;
mod clip;
pub mod damage;
pub mod encode;
pub mod pacing;
pub mod par;
pub mod raster;
pub mod transport;
pub mod underlay;

use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::prelude::BASE64_STANDARD;
use etui_core::input::Reply;
use etui_core::probe::Caps;
use etui_core::{EncodeStats, RenderStats, Renderer};

pub use etui_core::{App, Geometry, RunOptions, ScaleFn};

use canvas::Canvas;
use pacing::AckPacer;
use raster::ms;
use transport::{Shm, Transport};
use underlay::Underlay;

pub const TILE_TARGET_PX: u32 = 128;
/// kitty 0.47.4, as seen under Xvfb, sometimes does not show the first full frame after
/// startup until more pty input or an X event arrives. A small write after this delay
/// makes it show.
const NUDGE_DELAY: Duration = Duration::from_millis(150);

/// Runs `ui` in the controlling terminal, which must support the kitty graphics protocol.
pub fn run(ui: impl FnMut(&mut egui::Ui)) -> std::io::Result<()> {
    etui_core::run_ui(RunOptions::from_env(), KittyRenderer::new(), ui)
}

/// Runs `app` in the controlling terminal, optionally over an underlay.
pub fn run_app(
    opts: RunOptions,
    app: impl App,
    underlay: Option<Box<dyn Underlay>>,
) -> std::io::Result<()> {
    let mut r = KittyRenderer::new();
    r.underlay = underlay;
    etui_core::run_app(opts, r, app)
}

pub struct KittyRenderer {
    canvas: Canvas,
    transport: Transport,
    shm: Shm,
    /// Bytes sent before the next frame's tiles, such as the delete-all command after a
    /// resize.
    prefix: Vec<u8>,
    probe_name: String,
    /// The ids of the two graphics probe queries, for direct and for shm. They are unique
    /// per process, so that replies addressed to an earlier instance cannot be mistaken
    /// for ours.
    probe_ids: [u32; 2],
    last_error: Option<Instant>,
    nudge_at: Option<Instant>,
    /// True between `configure` and the next `render`. The framebuffer is blank then, so
    /// nothing is sent.
    awaiting_render: bool,
    underlay: Option<Box<dyn Underlay>>,
    pacer: AckPacer,
    /// True when the last encode sent pixels, so that an ack query follows it.
    ack_pending: bool,
    /// Set by `ETUI_LOG_ACKS=1`. Logs every ack and its round-trip time.
    log_acks: bool,
}

impl Default for KittyRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl KittyRenderer {
    pub fn new() -> Self {
        Self {
            // `ETUI_PARTIAL=0` redraws the whole canvas on every pass that changes anything.
            canvas: Canvas::new()
                .with_partial(std::env::var("ETUI_PARTIAL").map_or(true, |v| v != "0"))
                .with_threads(par::threads()),
            transport: Transport::Direct,
            shm: Shm::new(),
            prefix: Vec::new(),
            probe_name: format!("/etui-probe-{}", std::process::id()),
            probe_ids: {
                let base = 0x4554_0000 + (std::process::id() & 0x7fff) * 2;
                [base, base + 1]
            },
            last_error: None,
            nudge_at: None,
            awaiting_render: false,
            underlay: None,
            pacer: AckPacer::from_env(),
            ack_pending: false,
            log_acks: std::env::var("ETUI_LOG_ACKS").is_ok_and(|v| !v.is_empty() && v != "0"),
        }
    }

    /// Draws egui over `u`'s pixels instead of the panel colour.
    pub fn with_underlay(mut self, u: Box<dyn Underlay>) -> Self {
        self.underlay = Some(u);
        self
    }

    pub fn transport(&self) -> Transport {
        self.transport
    }
}

impl Renderer for KittyRenderer {
    fn probe_queries(&mut self) -> Vec<u8> {
        let [direct_id, shm_id] = self.probe_ids;
        let mut q = format!("\x1b_Gi={direct_id},s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\").into_bytes();
        let shm_ok = rustix::shm::open(
            self.probe_name.as_str(),
            rustix::shm::OFlags::CREATE | rustix::shm::OFlags::RDWR | rustix::shm::OFlags::TRUNC,
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
        )
        .and_then(|fd| rustix::io::write(&fd, &[255, 0, 0]).map(|_| ()));
        match shm_ok {
            Ok(()) => q.extend_from_slice(
                format!(
                    "\x1b_Gi={shm_id},s=1,v=1,a=q,t=s,f=24;{}\x1b\\",
                    BASE64_STANDARD.encode(self.probe_name.as_bytes())
                )
                .as_bytes(),
            ),
            Err(e) => eprintln!("[probe] cannot create shm probe object: {e}"),
        }
        q
    }

    fn probe_gfx_ids(&self) -> Vec<u32> {
        self.probe_ids.to_vec()
    }

    fn probe_result(&mut self, caps: &Caps) -> Result<(), String> {
        // kitty unlinks the object even for a=q, so ENOENT is the normal outcome.
        let _ = rustix::shm::unlink(self.probe_name.as_str());
        let ok = |id| caps.gfx.get(&id).is_some_and(|(ok, _)| *ok);
        let [direct_id, shm_id] = self.probe_ids;
        self.transport = match Transport::from_env() {
            Some(t) => t,
            None if ok(shm_id) => Transport::Shm,
            None if ok(direct_id) => Transport::Direct,
            None => {
                return Err(format!(
                    "terminal does not support the kitty graphics protocol (replies: {:?})",
                    caps.gfx
                ));
            }
        };
        eprintln!(
            "[kitty] transport={:?} ack_pacing={} max_in_flight={}",
            self.transport,
            self.pacer.enabled(),
            self.pacer.max_in_flight()
        );
        // This runs after the restore fence, once kitty has read everything it will read.
        let shm = self.shm.clone();
        etui_core::tty::on_emergency(move |caught| {
            // From here on no object is created, even by a frame still being encoded on
            // another thread while a signal or a panic ends the process.
            let names = shm.close();
            if caught == etui_core::tty::Caught::Stalled {
                // The terminal may still read the last frames when it resumes, and
                // unlinking their objects now would make it answer EBADF onto the user's
                // shell. Pacing limits them to about two frames, and kitty unlinks what
                // it reads.
                eprintln!("[kitty] terminal stalled: left unread shm objects for it to read");
                return;
            }
            let n = transport::unlink_names(&names);
            eprintln!("[kitty] unlinked {n} unread shm objects");
        });
        Ok(())
    }

    fn configure(&mut self, geom: &Geometry) {
        // The next render draws and marks every tile. Until then nothing is sent, because
        // encoding now would put the blank framebuffer on screen.
        self.canvas.resize(geom, TILE_TARGET_PX);
        self.awaiting_render = true;
        self.prefix = encode::DELETE_ALL.to_vec();
        eprintln!(
            "[kitty] configure canvas={}x{} tiles={} ({}x{} cells each)",
            geom.canvas_w,
            geom.canvas_h,
            self.canvas.grid.tiles.len(),
            self.canvas.grid.tile_cols,
            self.canvas.grid.tile_rows
        );
    }

    fn render(
        &mut self,
        ctx: &egui::Context,
        out: &mut egui::FullOutput,
        _geom: &Geometry,
    ) -> RenderStats {
        let t0 = Instant::now();
        let (w, h) = (self.canvas.raster.w as u32, self.canvas.raster.h as u32);
        let base = self
            .underlay
            .as_mut()
            .and_then(|u| u.pixels(w, h, out.pixels_per_point));
        let underlay_ms = ms(t0.elapsed());
        let stats = self.canvas.paint(ctx, out, base.as_ref());
        if !stats.skipped {
            self.awaiting_render = false;
        }
        RenderStats {
            underlay_ms,
            ..stats
        }
    }

    fn has_damage(&self) -> bool {
        if self.awaiting_render {
            return false;
        }
        !self.canvas.dirty.is_empty()
            || !self.prefix.is_empty()
            || self.nudge_at.is_some_and(|t| Instant::now() >= t)
    }

    fn wake_at(&self) -> Option<Instant> {
        match (self.nudge_at, self.pacer.deadline()) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn ready_for_pass(&mut self) -> bool {
        self.pacer.ready(Instant::now())
    }

    fn trailer(&mut self, buf: &mut Vec<u8>) {
        if std::mem::take(&mut self.ack_pending) {
            self.pacer.trailer(buf, Instant::now());
        }
    }

    fn encode(&mut self, buf: &mut Vec<u8>) -> EncodeStats {
        let t = Instant::now();
        let start_len = buf.len();
        if self.nudge_at.is_some_and(|n| t >= n) {
            self.nudge_at = None;
            encode::cup(buf, 0, 0);
            eprintln!("[kitty] nudge");
        }
        if !self.prefix.is_empty() {
            self.nudge_at = Some(t + NUDGE_DELAY);
        }
        buf.append(&mut self.prefix);
        let dirty = self.canvas.dirty.take();
        self.ack_pending = !dirty.is_empty();
        let shm = (self.transport == Transport::Shm).then_some(&self.shm);
        let (payload, failed) = transport::write_tiles(
            buf,
            &self.canvas.grid,
            self.canvas.raster.bytes(),
            &dirty,
            shm,
            self.canvas.threads(),
        );
        if failed {
            self.transport = Transport::Direct;
            // Tiles already sent over shm before the failure may never be read.
            self.canvas.invalidate();
        }
        EncodeStats {
            tiles: dirty.len(),
            payload_bytes: payload,
            pty_bytes: buf.len() - start_len,
            encode_ms: t.elapsed().as_secs_f64() * 1e3,
        }
    }

    fn on_reply(&mut self, reply: &Reply) {
        if let Reply::Gfx { id, .. } = reply
            && self.pacer.owns(*id)
        {
            if let Some(rtt) = self.pacer.on_ack(*id)
                && self.log_acks
            {
                eprintln!(
                    "[kitty] ack id={id} rtt_ms={:.2} in_flight={}",
                    rtt.as_secs_f64() * 1e3,
                    self.pacer.in_flight()
                );
            }
            return;
        }
        if let Reply::Gfx { id, ok: false, msg } = reply {
            eprintln!("[gfx-error] id={id} {msg}");
            if self
                .last_error
                .is_none_or(|t| t.elapsed().as_secs_f64() >= 1.0)
            {
                self.last_error = Some(Instant::now());
                self.canvas.invalidate();
            }
        }
    }

    fn teardown_bytes(&self) -> Vec<u8> {
        encode::DELETE_ALL.to_vec()
    }

    fn shutdown(&mut self) {
        // kitty and `probe_result` have normally unlinked this already, but not if we quit
        // early.
        let _ = rustix::shm::unlink(self.probe_name.as_str());
        // The emergency cleanup registered in `probe_result` unlinks the unread shm
        // objects, after the terminal has answered the restore fence.
        eprintln!(
            "[kitty] shutdown ({} shm objects written)",
            self.shm.written()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Pos2, RawInput, Rect, ViewportId, vec2};

    fn frame(ctx: &egui::Context, g: &Geometry) -> egui::FullOutput {
        let mut raw = RawInput {
            screen_rect: Some(Rect::from_min_size(
                Pos2::ZERO,
                vec2(g.canvas_w as f32, g.canvas_h as f32),
            )),
            ..Default::default()
        };
        raw.viewports
            .get_mut(&ViewportId::ROOT)
            .unwrap()
            .native_pixels_per_point = Some(1.0);
        ctx.run_ui(raw, |ui| {
            ui.label("hello");
        })
    }

    #[test]
    fn no_damage_between_configure_and_render() {
        let ctx = egui::Context::default();
        let mut r = KittyRenderer::new();
        let g = Geometry::from_cells(40, 10, 8, 16, 1.0);
        r.configure(&g);
        assert!(
            !r.has_damage(),
            "blank framebuffer must not be sent before a render"
        );
        let mut out = frame(&ctx, &g);
        r.render(&ctx, &mut out, &g);
        assert!(r.has_damage());
        let mut buf = Vec::new();
        let enc = r.encode(&mut buf);
        assert_eq!(enc.tiles, r.canvas.grid.tiles.len());
        assert!(buf.starts_with(encode::DELETE_ALL));
        // After a resize, again nothing is sent until the next render.
        let g2 = Geometry::from_cells(50, 12, 8, 16, 1.0);
        r.configure(&g2);
        assert!(!r.has_damage());
        let mut out = frame(&ctx, &g2);
        r.render(&ctx, &mut out, &g2);
        assert!(r.has_damage());
    }

    /// Renders `ctx` frames until one comes out identical to the previous one.
    fn settle(ctx: &egui::Context, r: &mut KittyRenderer, g: &Geometry) {
        for _ in 0..5 {
            let mut out = frame(ctx, g);
            if r.render(ctx, &mut out, g).skipped {
                return;
            }
            r.encode(&mut Vec::new());
        }
        panic!("never settled");
    }

    /// A one-colour underlay; the test changes its colour (and generation) from outside.
    struct Solid {
        color: std::rc::Rc<std::cell::Cell<(u64, [u8; 4])>>,
        rgba: Vec<u8>,
    }

    impl Underlay for Solid {
        fn pixels(&mut self, w: u32, h: u32, _ppp: f32) -> Option<underlay::UnderlayPixels<'_>> {
            let (generation, c) = self.color.get();
            self.rgba.clear();
            for _ in 0..w * h {
                self.rgba.extend_from_slice(&c);
            }
            Some(underlay::UnderlayPixels {
                x: 0,
                y: 0,
                w,
                h,
                rgba: &self.rgba,
                outside: [0, 0, 0, 255],
                generation,
            })
        }
    }

    #[test]
    fn identical_pass_is_skipped() {
        let ctx = egui::Context::default();
        let mut r = KittyRenderer::new();
        let g = Geometry::from_cells(40, 10, 8, 16, 1.0);
        r.configure(&g);
        let mut out = frame(&ctx, &g);
        assert!(!out.textures_delta.is_empty(), "the font atlas");
        assert!(!r.render(&ctx, &mut out, &g).skipped);
        r.encode(&mut Vec::new());
        settle(&ctx, &mut r, &g);
        assert!(!r.has_damage(), "a skipped pass adds no damage");
        let mut out = frame(&ctx, &g);
        let s = r.render(&ctx, &mut out, &g);
        assert!(s.skipped && s.raster_ms == 0.0 && s.hash_ms == 0.0);
        assert!(out.shapes.is_empty() && out.textures_delta.is_empty());
    }

    #[test]
    fn texture_delta_prevents_skip() {
        let ctx = egui::Context::default();
        let mut r = KittyRenderer::new();
        let g = Geometry::from_cells(40, 10, 8, 16, 1.0);
        r.configure(&g);
        settle(&ctx, &mut r, &g);
        let mut out = frame(&ctx, &g);
        out.textures_delta.free.insert(egui::TextureId::Managed(99));
        assert!(!r.render(&ctx, &mut out, &g).skipped);
        assert!(out.textures_delta.is_empty(), "applied, not dropped");
    }

    #[test]
    fn underlay_generation_change_rasterises() {
        let ctx = egui::Context::default();
        let color = std::rc::Rc::new(std::cell::Cell::new((1, [255; 4])));
        let solid = Solid {
            color: color.clone(),
            rgba: Vec::new(),
        };
        let mut r = KittyRenderer::new().with_underlay(Box::new(solid));
        let g = Geometry::from_cells(40, 10, 8, 16, 1.0);
        r.configure(&g);
        settle(&ctx, &mut r, &g);
        // White underlay under the label: the corner pixel is white, not panel grey.
        let corner = (g.canvas_w * g.canvas_h - 1) as usize;
        assert_eq!(r.canvas.raster.fb[corner], [255; 4]);
        let mut out = frame(&ctx, &g);
        assert!(r.render(&ctx, &mut out, &g).skipped);
        // Same shapes, new underlay generation: rasterised again.
        color.set((2, [0, 0, 0, 255]));
        let mut out = frame(&ctx, &g);
        let s = r.render(&ctx, &mut out, &g);
        assert!(!s.skipped && s.changed > 0);
        assert_eq!(r.canvas.raster.fb[corner], [0, 0, 0, 255]);
    }

    #[test]
    fn configure_disables_skip() {
        let ctx = egui::Context::default();
        let mut r = KittyRenderer::new();
        let g = Geometry::from_cells(40, 10, 8, 16, 1.0);
        r.configure(&g);
        settle(&ctx, &mut r, &g);
        r.configure(&g);
        let mut out = frame(&ctx, &g);
        let s = r.render(&ctx, &mut out, &g);
        assert!(!s.skipped && s.changed == r.canvas.grid.tiles.len());
        assert!(r.has_damage());
    }

    #[test]
    fn ack_reply_is_not_a_gfx_error() {
        let ctx = egui::Context::default();
        let mut r = KittyRenderer::new();
        r.pacer = AckPacer::new(7, 2, true);
        let g = Geometry::from_cells(40, 10, 8, 16, 1.0);
        r.configure(&g);
        let mut out = frame(&ctx, &g);
        r.render(&ctx, &mut out, &g);
        let mut buf = Vec::new();
        r.encode(&mut buf);
        let before = buf.len();
        r.trailer(&mut buf);
        assert!(buf.len() > before, "a frame with tiles gets an ack query");
        // A trailer without new tiles adds nothing.
        let n = buf.len();
        r.trailer(&mut buf);
        assert_eq!(buf.len(), n);
        let tail = String::from_utf8_lossy(&buf[before..]).into_owned();
        let id: u32 = tail
            .strip_prefix("\x1b_Gi=")
            .and_then(|t| t.split(',').next())
            .and_then(|v| v.parse().ok())
            .expect("ack id");
        assert_eq!(r.pacer.in_flight(), 1);
        // Even an error reply to our query is an ack, and invalidates nothing.
        r.on_reply(&Reply::Gfx {
            id,
            ok: false,
            msg: "ENOENT".into(),
        });
        assert_eq!(r.pacer.in_flight(), 0);
        assert!(r.last_error.is_none() && !r.has_damage());
    }

    #[test]
    fn shm_failure_in_a_threaded_pass_falls_back_to_direct() {
        let _lock = transport::tests::shm_lock();
        let ctx = egui::Context::default();
        let mut r = KittyRenderer::new();
        r.transport = Transport::Shm;
        r.canvas = Canvas::new().with_threads(4);
        let g = Geometry::from_cells(128, 42, 10, 19, 1.0);
        r.configure(&g);
        let mut out = frame(&ctx, &g);
        r.render(&ctx, &mut out, &g);
        let n = r.canvas.grid.tiles.len();
        assert!(n >= par::MIN_PARALLEL);
        // Another object already has the name that the 30th object of the pass gets.
        let taken = format!("/etui-{}-{}", std::process::id(), r.shm.written() + 30);
        let flags = rustix::shm::OFlags::CREATE | rustix::shm::OFlags::EXCL;
        rustix::shm::open(taken.as_str(), flags, rustix::fs::Mode::RUSR).unwrap();
        let mut buf = Vec::new();
        let enc = r.encode(&mut buf);
        let _ = rustix::shm::unlink(taken.as_str());
        assert_eq!(enc.tiles, n);
        // Every tile once and in order, some through shm and the others inline.
        let s = String::from_utf8(buf).unwrap();
        let ids: Vec<u32> = s
            .split("\x1b_Ga=T,")
            .skip(1)
            .map(|c| c.split("i=").nth(1).unwrap().split(',').next().unwrap())
            .map(|id| id.parse().unwrap())
            .collect();
        assert_eq!(ids, (1..=n as u32).collect::<Vec<_>>());
        assert!(s.contains("a=T,t=s,") && s.contains("a=T,t=d,"));
        assert_eq!(r.transport, Transport::Direct);
        assert_eq!(r.canvas.dirty.len(), n, "every tile is sent again");
        // kitty read none of the objects: the exit cleanup removes them all.
        r.shm.cleanup();
        assert_eq!(transport::tests::objects_left(), Vec::<String>::new());
    }

    #[test]
    fn probe_ids_are_per_process() {
        let r = KittyRenderer::new();
        let ids = r.probe_gfx_ids();
        assert_eq!(ids.len(), 2);
        assert_ne!(ids[0], ids[1]);
        assert!(ids.iter().all(|&i| i > 0x4554_0000));
    }
}
