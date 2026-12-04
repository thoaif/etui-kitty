//! Renders the demo without a terminal, through the same `Canvas` as the terminal path.
//! It can write a PNG and the accesskit widget rectangles, script clicks, and run a
//! benchmark.
//!
//! `render_png [--size WxH] [--ppp P] [--frames N] [--click LABEL|role=ROLE]… [--out F.png]
//!             [--rects F.tsv] [--bench] [--full]`
//!
//! `--full` redraws the whole canvas on every pass, as `ETUI_PARTIAL=0` does.

#[path = "demo/demo_app.rs"]
mod demo_app;

use std::io::Write as _;
use std::time::Instant;

use egui::{Event, Modifiers, PointerButton, Pos2, RawInput, Rect, ViewportId, vec2};
use etui_core::Geometry;
use etui_kitty::canvas::Canvas;
use etui_kitty::par;
use etui_kitty::raster::ms;
use etui_kitty::transport::{Shm, write_tiles, zlib1};

/// Simulated seconds per frame: long enough that egui animations finish in a frame or two.
const DT: f64 = 0.25;

struct Args {
    w: u32,
    h: u32,
    ppp: f32,
    frames: usize,
    clicks: Vec<String>,
    out: Option<String>,
    rects: Option<String>,
    bench: bool,
    full: bool,
}

fn parse_args() -> Args {
    let mut a = Args {
        w: 1280,
        h: 798,
        ppp: 19.0 / 17.0,
        frames: 3,
        clicks: Vec::new(),
        out: None,
        rects: None,
        bench: false,
        full: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut val = || it.next().unwrap_or_else(|| panic!("{arg} needs a value"));
        match arg.as_str() {
            "--size" => {
                let v = val();
                let (w, h) = v.split_once('x').expect("--size WxH");
                a.w = w.parse().unwrap();
                a.h = h.parse().unwrap();
            }
            "--ppp" => a.ppp = val().parse().unwrap(),
            "--frames" => a.frames = val().parse().unwrap(),
            "--click" => a.clicks.push(val()),
            "--out" => a.out = Some(val()),
            "--rects" => a.rects = Some(val()),
            "--bench" => a.bench = true,
            "--full" => a.full = true,
            other => panic!("unknown argument {other}"),
        }
    }
    a
}

/// The cell size used for a headless canvas: kitty's 10×19 at ppp 19/17, otherwise about
/// 17·ppp tall.
fn geometry(w: u32, h: u32, ppp: f32) -> Geometry {
    let (cw, ch) = if (ppp - 19.0 / 17.0).abs() < 0.01 {
        (10, 19)
    } else {
        let ch = (17.0 * ppp).round() as u32;
        (((ch as f32) * 10.0 / 19.0).round() as u32, ch)
    };
    Geometry::from_cells(w / cw, h / ch, cw, ch, ppp)
}

#[derive(Clone)]
struct WidgetRect {
    role: String,
    label: String,
    /// Canvas pixels.
    rect: Rect,
}

struct Headless {
    ctx: egui::Context,
    app: demo_app::DemoApp,
    canvas: Canvas,
    g: Geometry,
    frame: u64,
    rects: Vec<WidgetRect>,
}

#[derive(Default, Clone, Copy)]
struct FrameStats {
    ui: f64,
    /// Comparing the shapes with the last pass's.
    cmp: f64,
    tess: f64,
    /// Filling the background and rasterising.
    raster: f64,
    hash: f64,
    /// Tiles drawn again.
    redrawn: usize,
    idle: bool,
}

impl Headless {
    fn new(g: Geometry, accesskit: bool, partial: bool, threads: usize) -> Self {
        let ctx = egui::Context::default();
        if accesskit {
            ctx.enable_accesskit();
        }
        let mut canvas = Canvas::new().with_partial(partial).with_threads(threads);
        canvas.resize(&g, etui_kitty::TILE_TARGET_PX);
        Self {
            ctx,
            app: demo_app::DemoApp::default(),
            canvas,
            g,
            frame: 0,
            rects: Vec::new(),
        }
    }

    fn step(&mut self, events: Vec<Event>) -> FrameStats {
        let ppp = self.g.native_ppp;
        let mut raw = RawInput {
            screen_rect: Some(Rect::from_min_size(
                Pos2::ZERO,
                vec2(self.g.canvas_w as f32, self.g.canvas_h as f32) / ppp,
            )),
            time: Some(self.frame as f64 * DT),
            max_texture_side: Some(8192),
            events,
            ..Default::default()
        };
        raw.viewports
            .get_mut(&ViewportId::ROOT)
            .unwrap()
            .native_pixels_per_point = Some(ppp);
        self.frame += 1;
        let t = Instant::now();
        let app = &mut self.app;
        let mut out = self.ctx.run_ui(raw, |ui| app.ui(ui));
        let ui = ms(t.elapsed());
        if let Some(upd) = out.platform_output.accesskit_update.take() {
            self.rects = widget_rects(&upd, ppp);
        }
        let idle = out
            .viewport_output
            .get(&ViewportId::ROOT)
            .is_none_or(|v| v.repaint_delay == std::time::Duration::MAX);
        let s = self.canvas.paint(&self.ctx, &mut out, None);
        FrameStats {
            ui,
            cmp: s.cmp_ms,
            tess: s.tess_ms,
            raster: s.copy_ms + s.raster_ms,
            hash: s.hash_ms,
            redrawn: s.redrawn,
            idle,
        }
    }

    /// Steps without input until egui stops asking for repaints (at most `max` frames).
    fn settle(&mut self, max: usize) -> usize {
        for i in 0..max {
            if self.step(Vec::new()).idle {
                return i + 1;
            }
        }
        max
    }

    /// `label` matches a widget's accesskit label, or `role=Role` its role (topmost first).
    fn center_of(&self, label: &str) -> Pos2 {
        let r = self
            .rects
            .iter()
            .filter(|r| match label.strip_prefix("role=") {
                Some(role) => r.role == role,
                None => r.label == label,
            })
            .min_by(|a, b| {
                (a.rect.min.y, a.rect.min.x)
                    .partial_cmp(&(b.rect.min.y, b.rect.min.x))
                    .unwrap()
            })
            .unwrap_or_else(|| panic!("no widget matching {label:?}"));
        (r.rect.center().to_vec2() / self.g.native_ppp).to_pos2()
    }

    fn click(&mut self, label: &str) {
        let pos = self.center_of(label);
        let btn = |pressed| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        self.step(vec![Event::PointerMoved(pos), btn(true)]);
        self.step(vec![btn(false)]);
        // Let whatever the click opened (popups, windows) show up in the next tree update.
        self.step(Vec::new());
    }

    /// The raw size and the zlib level 1 size, in bytes, of the tiles `dirty`.
    fn dirty_bytes(&self, dirty: &[usize]) -> (usize, usize) {
        let mut scratch = Vec::new();
        let (mut z, mut raw) = (0, 0);
        for &i in dirty {
            self.canvas
                .grid
                .copy_tile(i, self.canvas.raster.bytes(), &mut scratch);
            raw += scratch.len();
            z += zlib1(&scratch).len();
        }
        (raw, z)
    }

    /// Milliseconds to write the tiles `dirty` as kitty images, through `shm` or inline.
    /// The shm objects are unlinked afterwards (not timed), as kitty does once it has read
    /// them.
    fn encode_ms(&self, dirty: &[usize], shm: Option<&Shm>) -> f64 {
        let mut buf = Vec::new();
        let t = Instant::now();
        let (_, failed) = write_tiles(
            &mut buf,
            &self.canvas.grid,
            self.canvas.raster.bytes(),
            dirty,
            shm,
            self.canvas.threads(),
        );
        let elapsed = ms(t.elapsed());
        if let Some(s) = shm {
            s.cleanup();
        }
        assert!(!failed, "shm write failed");
        elapsed
    }
}

/// `median (min–max)`.
fn spread(v: &[f64], digits: usize) -> String {
    let mut v = v.to_vec();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    format!(
        "{:.digits$} ({:.digits$}–{:.digits$})",
        v[v.len() / 2],
        v[0],
        v[v.len() - 1]
    )
}

fn widget_rects(upd: &egui::accesskit::TreeUpdate, ppp: f32) -> Vec<WidgetRect> {
    let ppp = ppp as f64;
    upd.nodes
        .iter()
        .filter_map(|(_id, node)| {
            let b = node.bounds()?;
            Some(WidgetRect {
                role: format!("{:?}", node.role()),
                label: node.label().unwrap_or("").replace(['\t', '\n'], " "),
                rect: Rect::from_min_max(
                    Pos2::new((b.x0 * ppp) as f32, (b.y0 * ppp) as f32),
                    Pos2::new((b.x1 * ppp) as f32, (b.y1 * ppp) as f32),
                ),
            })
        })
        .collect()
}

fn main() {
    let a = parse_args();
    if a.bench {
        bench(!a.full);
        return;
    }
    let g = geometry(a.w, a.h, a.ppp);
    let mut hl = Headless::new(g, true, !a.full, 1);
    let s = hl.step(Vec::new());
    eprintln!(
        "frame 0: run_ui {:.2}ms tess {:.2}ms raster {:.2}ms hash {:.2}ms",
        s.ui, s.tess, s.raster, s.hash
    );
    for label in &a.clicks {
        hl.click(label);
        eprintln!("clicked {label:?}");
    }
    for _ in 1..a.frames.max(1) {
        hl.step(Vec::new());
    }
    let n = hl.settle(20);
    eprintln!("settled after {n} frames; {} frames total", hl.frame);
    if let Some(path) = &a.rects {
        mkdir_for(path);
        let mut f = std::fs::File::create(path).unwrap();
        let mut rects = hl.rects.clone();
        rects.sort_by(|a, b| {
            (a.rect.min.y, a.rect.min.x)
                .partial_cmp(&(b.rect.min.y, b.rect.min.x))
                .unwrap()
        });
        for r in &rects {
            writeln!(
                f,
                "{}\t{}\t{:.0}\t{:.0}\t{:.0}\t{:.0}",
                r.role, r.label, r.rect.min.x, r.rect.min.y, r.rect.max.x, r.rect.max.y
            )
            .unwrap();
        }
        eprintln!("wrote {} rects to {path}", rects.len());
    }
    if let Some(path) = &a.out {
        write_png(path, hl.canvas.raster.bytes(), g.canvas_w, g.canvas_h);
        eprintln!("wrote {path} ({}x{})", g.canvas_w, g.canvas_h);
    }
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

/// Two tables with one row per canvas size. The first is the cost of a pass in which the
/// pointer moves onto a button or off it, which changes one or two tiles. The second
/// times the per-tile work, as `median (min–max)` of 20 passes. It covers a pass that
/// redraws, hashes and sends every tile, as scrolling a full view does, and the hover.
/// For the hover, hashing is timed in the pass in which the pointer moved, and writing
/// is timed for the tiles that were dirty once the hover had settled.
fn bench(partial: bool) {
    let threads = par::threads();
    let mut per_tile = Vec::new();
    let shm = Shm::new();
    println!(
        "| canvas | ppp | tiles | first frame: run_ui + raster | run_ui | compare | tessellate | raster | xxh3 hash | hover: tiles redrawn | hover: frames | hover: dirty tiles | hover: raw bytes | hover: zlib-1 bytes |"
    );
    println!("|---|---|---|---|---|---|---|---|---|---|---|---|---|---|");
    for (w, h, ppp) in [
        (1280, 798, 19.0 / 17.0),
        (1920, 1080, 1.0),
        (3840, 2160, 2.0),
    ] {
        let g = geometry(w, h, ppp);
        // Widget rectangles from an accesskit-enabled run; timings from a plain one.
        let reset = {
            let mut probe = Headless::new(g, true, partial, threads);
            probe.step(Vec::new());
            probe.step(Vec::new());
            probe.center_of("Reset")
        };
        let mut hl = Headless::new(g, false, partial, threads);
        let first = hl.step(Vec::new());
        hl.settle(20);
        hl.canvas.dirty.take();
        // Empty panel area below the widgets (no hover effects there).
        let away = Pos2::new(reset.x, 0.9 * g.canvas_h as f32 / ppp);
        let mut cols: [Vec<f64>; 10] = Default::default();
        // Hover: hashing, encode over shm, encode inline.
        let mut hover: [Vec<f64>; 3] = Default::default();
        for i in 0..20 {
            let pos = if i % 2 == 0 { reset } else { away };
            let s = hl.step(vec![Event::PointerMoved(pos)]);
            let n = 1 + hl.settle(20);
            let dirty = hl.canvas.dirty.take();
            let (r, zz) = hl.dirty_bytes(&dirty);
            let t = dirty.len();
            hover[0].push(s.hash);
            hover[1].push(hl.encode_ms(&dirty, Some(&shm)));
            hover[2].push(hl.encode_ms(&dirty, None));
            let row = [
                s.ui,
                s.cmp,
                s.tess,
                s.raster,
                s.hash,
                s.redrawn as f64,
                n as f64,
                t as f64,
                r as f64,
                zz as f64,
            ];
            for (col, v) in cols.iter_mut().zip(row) {
                col.push(v);
            }
        }
        let [ui, cmp, tess, raster, hash, redrawn, frames, tiles, raw, z] = cols.map(median);
        println!(
            "| {}×{} | {:.4} | {} | {:.2} + {:.2} ms | {ui:.2} ms | {cmp:.3} ms | {tess:.3} ms | {raster:.3} ms | {hash:.3} ms | {redrawn:.0} | {frames:.0} | {tiles:.0} | {raw:.0} | {z:.0} |",
            g.canvas_w,
            g.canvas_h,
            ppp,
            hl.canvas.grid.tiles.len(),
            first.ui,
            first.raster,
        );
        // The whole canvas: partial redraw off, and the hashes forgotten before each pass.
        let mut full = Headless::new(g, false, false, threads);
        full.step(Vec::new());
        full.settle(20);
        let mut whole: [Vec<f64>; 4] = Default::default();
        for i in 0..20 {
            let pos = if i % 2 == 0 { reset } else { away };
            full.canvas.grid.invalidate();
            let s = full.step(vec![Event::PointerMoved(pos)]);
            let dirty = full.canvas.dirty.take();
            assert_eq!(dirty.len(), full.canvas.grid.tiles.len());
            whole[0].push(s.raster);
            whole[1].push(s.hash);
            whole[2].push(full.encode_ms(&dirty, Some(&shm)));
            whole[3].push(full.encode_ms(&dirty, None));
            full.settle(20);
            full.canvas.dirty.take();
        }
        per_tile.push(format!(
            "| {}×{} | {} | {} | {} | {} | {} | {tiles:.0} | {} | {} | {} |",
            g.canvas_w,
            g.canvas_h,
            hl.canvas.grid.tiles.len(),
            spread(&whole[0], 2),
            spread(&whole[1], 2),
            spread(&whole[2], 2),
            spread(&whole[3], 2),
            spread(&hover[0], 3),
            spread(&hover[1], 3),
            spread(&hover[2], 3),
        ));
    }
    println!();
    println!("Hashing and encoding on up to {threads} threads (ETUI_THREADS).");
    println!();
    println!(
        "| canvas | tiles | whole canvas: raster | hashing | encode shm | encode direct | hover: dirty tiles once settled | hover: hashing in the first pass | hover: encode shm, dirty tiles | hover: encode direct, dirty tiles |"
    );
    println!("|---|---|---|---|---|---|---|---|---|---|");
    for row in per_tile {
        println!("{row}");
    }
}

fn mkdir_for(path: &str) {
    if let Some(dir) = std::path::Path::new(path).parent() {
        std::fs::create_dir_all(dir).unwrap();
    }
}

fn write_png(path: &str, rgba: &[u8], w: u32, h: u32) {
    mkdir_for(path);
    let file = std::fs::File::create(path).unwrap();
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header().unwrap().write_image_data(rgba).unwrap();
}
