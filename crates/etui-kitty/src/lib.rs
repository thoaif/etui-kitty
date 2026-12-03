//! egui in kitty: CPU raster → cell-aligned tile damage → kitty graphics protocol.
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

pub mod damage;
pub mod encode;
pub mod pacing;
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

use damage::{DirtySet, TileGrid};
use pacing::AckPacer;
use raster::{Raster, ms};
use transport::{Shm, Transport, zlib1};
use underlay::Underlay;

pub const TILE_TARGET_PX: u32 = 128;
/// kitty 0.47.4 (seen under Xvfb) sometimes does not show the first full frame after
/// startup until more pty input or an X event arrives; a tiny follow-up write fixes it.
const NUDGE_DELAY: Duration = Duration::from_millis(150);

/// Runs `ui` in the controlling terminal (kitty graphics protocol required).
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

/// What the framebuffer was last rasterised from: an identical pass needs no raster.
#[derive(PartialEq)]
struct RasterKey {
    shapes: Vec<egui::epaint::ClippedShape>,
    ppp: f32,
    underlay: Option<u64>,
}

pub struct KittyRenderer {
    raster: Raster,
    grid: TileGrid,
    dirty: DirtySet,
    transport: Transport,
    shm: Shm,
    scratch: Vec<u8>,
    /// Sent before the next frame's tiles (e.g. delete-all after a resize).
    prefix: Vec<u8>,
    probe_name: String,
    /// Graphics probe query ids (direct, shm), unique per process so replies addressed to
    /// an earlier instance can't be mistaken for ours.
    probe_ids: [u32; 2],
    last_error: Option<Instant>,
    nudge_at: Option<Instant>,
    /// Between `configure` and the next `render` the framebuffer is blank: send nothing.
    awaiting_render: bool,
    underlay: Option<Box<dyn Underlay>>,
    last: Option<RasterKey>,
    pacer: AckPacer,
    /// The last encode sent pixels: follow it with an ack query.
    ack_pending: bool,
    /// `ETUI_LOG_ACKS=1`: log every ack and its round trip.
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
            raster: Raster::new(),
            grid: TileGrid::default(),
            dirty: DirtySet::default(),
            transport: Transport::Direct,
            shm: Shm::new(),
            scratch: Vec::new(),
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
            last: None,
            pacer: AckPacer::from_env(),
            ack_pending: false,
            log_acks: std::env::var("ETUI_LOG_ACKS").is_ok_and(|v| !v.is_empty() && v != "0"),
        }
    }

    /// Draw egui over `u`'s pixels instead of the panel colour.
    pub fn with_underlay(mut self, u: Box<dyn Underlay>) -> Self {
        self.underlay = Some(u);
        self
    }

    pub fn transport(&self) -> Transport {
        self.transport
    }

    fn invalidate(&mut self) {
        self.grid.invalidate();
        self.dirty.mark_all();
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
        // Runs after the restore fence, i.e. once kitty has read everything it will read.
        let recent = self.shm.recent();
        etui_core::tty::on_emergency(move |caught| {
            if caught == etui_core::tty::Caught::Stalled {
                // The terminal may still read the last frames when it resumes: unlinking
                // their objects now would make it answer EBADF onto the user's shell.
                // Pacing bounds them to about two frames; kitty unlinks what it reads.
                let left = transport::count_existing(&recent);
                eprintln!(
                    "[kitty] terminal stalled: left {left} unread shm objects for it to read"
                );
                return;
            }
            let n = transport::cleanup_names(&recent);
            eprintln!("[kitty] unlinked {n} unread shm objects");
        });
        Ok(())
    }

    fn configure(&mut self, geom: &Geometry) {
        self.raster
            .resize(geom.canvas_w as usize, geom.canvas_h as usize);
        self.grid = TileGrid::new(geom, TILE_TARGET_PX);
        // Zero hashes make the next render mark every tile; until then nothing is sent
        // (encoding now would put the blank framebuffer on screen).
        self.dirty = DirtySet::new(self.grid.tiles.len());
        self.grid.invalidate();
        self.awaiting_render = true;
        self.prefix = encode::DELETE_ALL.to_vec();
        eprintln!(
            "[kitty] configure canvas={}x{} tiles={} ({}x{} cells each)",
            geom.canvas_w,
            geom.canvas_h,
            self.grid.tiles.len(),
            self.grid.tile_cols,
            self.grid.tile_rows
        );
    }

    fn render(
        &mut self,
        ctx: &egui::Context,
        out: &mut egui::FullOutput,
        _geom: &Geometry,
    ) -> RenderStats {
        let t0 = Instant::now();
        let (w, h) = (self.raster.w as u32, self.raster.h as u32);
        let base = self
            .underlay
            .as_mut()
            .and_then(|u| u.pixels(w, h, out.pixels_per_point));
        let t1 = Instant::now();
        // Same shapes over the same underlay at the same scale, no texture change: the
        // framebuffer would come out identical, so skip the raster and the hashing.
        let key = RasterKey {
            shapes: std::mem::take(&mut out.shapes),
            ppp: out.pixels_per_point,
            underlay: base.as_ref().map(|b| b.generation),
        };
        let skip = !self.awaiting_render
            && out.textures_delta.is_empty()
            && self.last.as_ref() == Some(&key);
        let mut stats = RenderStats {
            underlay_ms: ms(t1 - t0),
            skipped: skip,
            ..Default::default()
        };
        if skip {
            stats.cmp_ms = ms(t1.elapsed());
            return stats;
        }
        out.shapes = key.shapes.clone();
        self.last = Some(key);
        stats.cmp_ms = ms(t1.elapsed());
        let t = self.raster.render_over(ctx, out, base.as_ref());
        let (hash_ms, changed) = self.grid.update(self.raster.bytes(), &mut self.dirty);
        self.awaiting_render = false;
        stats.tess_ms = t.tess_ms;
        stats.copy_ms = t.copy_ms;
        stats.raster_ms = t.raster_ms;
        stats.hash_ms = hash_ms;
        stats.changed = changed;
        stats
    }

    fn has_damage(&self) -> bool {
        if self.awaiting_render {
            return false;
        }
        !self.dirty.is_empty()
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
        let dirty = self.dirty.take();
        self.ack_pending = !dirty.is_empty();
        let mut payload = 0;
        let mut failed = false;
        for &i in &dirty {
            self.grid
                .copy_tile(i, self.raster.bytes(), &mut self.scratch);
            let tile = &self.grid.tiles[i];
            encode::cup(buf, tile.cell_row, tile.cell_col);
            if self.transport == Transport::Shm {
                match self.shm.put(&self.scratch) {
                    Ok(name) => {
                        encode::tile_shm(buf, tile.id, tile.w, tile.h, &name);
                        payload += self.scratch.len();
                        continue;
                    }
                    Err(e) => {
                        eprintln!("[kitty] shm put failed ({e}); switching to direct");
                        self.transport = Transport::Direct;
                        failed = true;
                    }
                }
            }
            let z = zlib1(&self.scratch);
            if z.len() < self.scratch.len() {
                payload += z.len();
                encode::tile_direct(buf, tile.id, tile.w, tile.h, &z, true);
            } else {
                payload += self.scratch.len();
                encode::tile_direct(buf, tile.id, tile.w, tile.h, &self.scratch, false);
            }
        }
        if failed {
            // Tiles already sent over shm before the failure may never be read.
            self.invalidate();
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
                self.invalidate();
            }
        }
    }

    fn teardown_bytes(&self) -> Vec<u8> {
        encode::DELETE_ALL.to_vec()
    }

    fn shutdown(&mut self) {
        // Normally already gone (kitty unlinks it, probe_result too); not if we quit early.
        let _ = rustix::shm::unlink(self.probe_name.as_str());
        // Unread shm objects are unlinked by the emergency cleanup registered in
        // `probe_result`, after the terminal answered the restore fence.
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
        assert_eq!(enc.tiles, r.grid.tiles.len());
        assert!(buf.starts_with(encode::DELETE_ALL));
        // A resize: again nothing until the next render.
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
        assert_eq!(r.raster.fb[corner], [255; 4]);
        let mut out = frame(&ctx, &g);
        assert!(r.render(&ctx, &mut out, &g).skipped);
        // Same shapes, new underlay generation: rasterised again.
        color.set((2, [0, 0, 0, 255]));
        let mut out = frame(&ctx, &g);
        let s = r.render(&ctx, &mut out, &g);
        assert!(!s.skipped && s.changed > 0);
        assert_eq!(r.raster.fb[corner], [0, 0, 0, 255]);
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
        assert!(!s.skipped && s.changed == r.grid.tiles.len());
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
    fn probe_ids_are_per_process() {
        let r = KittyRenderer::new();
        let ids = r.probe_gfx_ids();
        assert_eq!(ids.len(), 2);
        assert_ne!(ids[0], ids[1]);
        assert!(ids.iter().all(|&i| i > 0x4554_0000));
    }
}
