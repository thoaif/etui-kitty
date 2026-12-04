//! Redrawing only the tiles around a change must give the picture a full redraw gives.
//!
//! Each test drives a UI through scripted input and paints every pass twice from the same
//! shapes: once with partial redraws, once redrawing everything. The two framebuffers are
//! compared after every pass.

use egui::epaint::{ClippedShape, Primitive, TextShape};
use egui::{
    Color32, ColorImage, Event, FontId, Key, Modifiers, PointerButton, Pos2, RawInput, Rect, Shape,
    Stroke, ViewportId, pos2, vec2,
};
use etui_core::Geometry;
use etui_kitty::TILE_TARGET_PX;
use etui_kitty::canvas::{Canvas, reach};
use etui_kitty::underlay::UnderlayPixels;

/// The rasteriser interpolates colours and texture coordinates in steps from where it
/// starts drawing a triangle, and a region's edge moves that start. The rounding can come
/// out one step different, once for each translucent layer on a pixel.
const ROUNDING: u8 = 2;

/// A small deterministic generator, so a failure names a frame that can be replayed.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        (self.next() >> 20) % n
    }
    fn unit(&mut self) -> f32 {
        self.below(10_000) as f32 / 10_000.0
    }
}

/// One pass's input: mostly pointer motion, with clicks, drags, wheel steps and keys.
struct Script {
    rng: Rng,
    size: egui::Vec2,
    pos: Pos2,
    down: bool,
}

impl Script {
    fn events(&mut self) -> Vec<Event> {
        let mut ev = Vec::new();
        let button = |pos, pressed| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        match self.rng.below(100) {
            // Jump anywhere.
            0..20 => {
                self.pos = pos2(self.rng.unit() * self.size.x, self.rng.unit() * self.size.y);
                ev.push(Event::PointerMoved(self.pos));
            }
            // A small step: hover effects, and drags while the button is down.
            20..55 => {
                self.pos += vec2(self.rng.unit() - 0.5, self.rng.unit() - 0.5) * 40.0;
                self.pos = self.pos.clamp(Pos2::ZERO, self.size.to_pos2());
                ev.push(Event::PointerMoved(self.pos));
            }
            55..75 => {
                self.down = !self.down;
                ev.push(button(self.pos, self.down));
            }
            75..85 => ev.push(Event::MouseWheel {
                unit: egui::MouseWheelUnit::Line,
                delta: vec2(0.0, if self.rng.below(2) == 0 { 1.0 } else { -1.0 }),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Unknown,
                modifiers: Modifiers::NONE,
            }),
            85..90 => {
                let key =
                    [Key::Tab, Key::Enter, Key::ArrowDown, Key::Escape][self.rng.below(4) as usize];
                for pressed in [true, false] {
                    ev.push(Event::Key {
                        key,
                        physical_key: None,
                        pressed,
                        repeat: false,
                        modifiers: Modifiers::NONE,
                    });
                }
            }
            90..93 => ev.push(Event::Text("ab".into())),
            // Nothing: animations run on, or the pass is skipped.
            _ => {}
        }
        ev
    }
}

/// Pixels under the UI for one pass: a rectangle smaller than the canvas, so both the
/// copy and the `outside` colour are exercised.
struct Under {
    generation: u64,
    rgba: Vec<u8>,
}

impl Under {
    const X: u32 = 37;
    const Y: u32 = 21;

    fn new(g: &Geometry, generation: u64) -> Self {
        let (w, h) = (g.canvas_w - 2 * Self::X, g.canvas_h - 2 * Self::Y);
        // Every pixel differs from its neighbours, so a copy that lands one off shows.
        let rgba = (0..h)
            .flat_map(|y| (0..w).map(move |x| (x, y)))
            .flat_map(|(x, y)| [(x * 7) as u8, (y * 5) as u8, generation as u8, 255])
            .collect();
        Self { generation, rgba }
    }

    fn pixels(&self, g: &Geometry) -> UnderlayPixels<'_> {
        UnderlayPixels {
            x: Self::X,
            y: Self::Y,
            w: g.canvas_w - 2 * Self::X,
            h: g.canvas_h - 2 * Self::Y,
            rgba: &self.rgba,
            outside: [9, 9, 9, 255],
            generation: self.generation,
        }
    }
}

#[derive(Default)]
struct Totals {
    passes: usize,
    skipped: usize,
    /// Passes that drew some of the tiles, not all.
    partial: usize,
    redrawn: usize,
    /// Tiles whose pixels changed, with partial redraws and with full ones.
    changed: usize,
    changed_full: usize,
    /// Largest difference in one colour channel between the two framebuffers.
    max_diff: u8,
}

/// Runs `ui` for `frames` passes over `under(frame)` and compares the canvas that draws
/// partially with the one that draws everything, after each pass.
fn drive(
    g: Geometry,
    frames: usize,
    seed: u64,
    mut under: impl FnMut(usize) -> Option<Under>,
    mut ui: impl FnMut(&mut egui::Ui),
) -> Totals {
    let ctx = egui::Context::default();
    egui_extras::install_image_loaders(&ctx);
    let mut partial = Canvas::new();
    let mut full = Canvas::new().with_partial(false);
    partial.resize(&g, TILE_TARGET_PX);
    full.resize(&g, TILE_TARGET_PX);
    let ppp = g.native_ppp;
    let size = vec2(g.canvas_w as f32, g.canvas_h as f32) / ppp;
    let mut script = Script {
        rng: Rng(seed),
        size,
        pos: Pos2::ZERO,
        down: false,
    };
    let mut time = 0.0;
    let mut totals = Totals::default();
    for frame in 0..frames {
        // Mostly animation-sized steps, sometimes long enough for one to finish.
        let long = script.rng.below(8) == 0;
        time += if long { 0.7 } else { 1.0 / 60.0 };
        let mut raw = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
            time: Some(time),
            max_texture_side: Some(8192),
            events: script.events(),
            ..Default::default()
        };
        raw.viewports
            .get_mut(&ViewportId::ROOT)
            .unwrap()
            .native_pixels_per_point = Some(ppp);
        let mut out = ctx.run_ui(raw, &mut ui);
        let mut out_full = out.clone();
        for shape in &out.shapes {
            assert_drawn_within_reach(&ctx, shape, ppp, frame);
        }
        let under = under(frame);
        let base = under.as_ref().map(|u| u.pixels(&g));
        let a = partial.paint(&ctx, &mut out, base.as_ref());
        let b = full.paint(&ctx, &mut out_full, base.as_ref());
        assert_eq!(
            a.skipped, b.skipped,
            "frame {frame}: both must agree on whether anything changed"
        );
        totals.passes += 1;
        totals.skipped += usize::from(a.skipped);
        totals.partial += usize::from(!a.skipped && a.redrawn < partial.grid.tiles.len());
        totals.redrawn += a.redrawn;
        totals.changed += a.changed;
        totals.changed_full += b.changed;

        let w = partial.raster.w;
        let rows = partial.raster.fb.chunks_exact(w);
        for (y, (p_row, f_row)) in rows.zip(full.raster.fb.chunks_exact(w)).enumerate() {
            if p_row == f_row {
                continue;
            }
            for (x, (p, f)) in p_row.iter().zip(f_row).enumerate() {
                let d = (0..4).map(|k| p[k].abs_diff(f[k])).max().unwrap();
                assert!(
                    d <= ROUNDING,
                    "frame {frame} (seed {seed}): pixel ({x}, {y}) is {p:?}, \
                     a full redraw gives {f:?}"
                );
                totals.max_diff = totals.max_diff.max(d);
            }
        }
    }
    totals
}

/// A partial redraw relies on `reach` holding every pixel a shape colours. Tessellates
/// `shape` on its own and checks that its triangles stay inside.
fn assert_drawn_within_reach(ctx: &egui::Context, shape: &ClippedShape, ppp: f32, frame: usize) {
    let mut drawn = Rect::NOTHING;
    for prim in ctx.tessellate(vec![shape.clone()], ppp) {
        if let Primitive::Mesh(mesh) = &prim.primitive {
            drawn = drawn.union(mesh.calc_bounds());
        }
    }
    let drawn = drawn.intersect(shape.clip_rect) * ppp;
    if !drawn.is_positive() {
        return;
    }
    let reach = reach(shape, ppp, &ctx.tessellation_options(|o| *o));
    let inside = reach.is_some_and(|r| {
        r.x0 as f32 <= drawn.min.x.max(0.0)
            && r.y0 as f32 <= drawn.min.y.max(0.0)
            && drawn.max.x <= r.x1 as f32
            && drawn.max.y <= r.y1 as f32
    });
    assert!(
        inside,
        "frame {frame}: triangles at {drawn:?} px, outside the reach {reach:?} of {shape:?}"
    );
}

fn check(name: &str, g: &Geometry, t: &Totals) {
    let tiles = Canvas::tile_count(g, TILE_TARGET_PX);
    let drawn = t.passes - t.skipped;
    eprintln!(
        "{name} at {}×{}: {} passes, {} skipped, {} of {drawn} drawn partially, \
         {:.1} of {tiles} tiles per drawn pass; {} tiles changed ({} with full redraws); \
         largest channel difference {}",
        g.canvas_w,
        g.canvas_h,
        t.passes,
        t.skipped,
        t.partial,
        t.redrawn as f64 / drawn.max(1) as f64,
        t.changed,
        t.changed_full,
        t.max_diff
    );
    // Rounding at a region's edge can make a redrawn tile look changed when it is not.
    // That costs bytes on the wire, so it must stay rare.
    assert!(
        t.changed * 10 <= t.changed_full * 11,
        "partial redraws marked {} tiles as changed, full redraws {}",
        t.changed,
        t.changed_full
    );
}

#[test]
fn egui_demo_matches_a_full_redraw() {
    for (cols, rows, cw, ch, ppp, seed) in [
        (128, 42, 10, 19, 19.0 / 17.0, 1),
        (192, 60, 10, 18, 1.0, 2),
        (150, 50, 13, 26, 1.5, 3),
    ] {
        let g = Geometry::from_cells(cols, rows, cw, ch, ppp);
        let mut demo = egui_demo_lib::DemoWindows::default();
        let t = drive(
            g,
            600,
            seed,
            |_| None,
            |ui| {
                demo.logic(ui.ctx());
                demo.ui(ui);
            },
        );
        check("egui demo", &g, &t);
        assert!(
            t.partial * 2 > t.passes - t.skipped,
            "most passes should redraw only part of the canvas"
        );
    }
}

#[test]
fn wide_canvas_matches_a_full_redraw() {
    let g = Geometry::from_cells(260, 60, 20, 20, 2.0);
    let mut pass = 0;
    let t = drive(
        g,
        6,
        5,
        |_| None,
        |ui| {
            pass += 1;
            let p = ui.painter();
            // On a whole-canvas pass, egui batches these into one mesh over 4096 px wide.
            p.circle_filled(pos2(200.3, 120.2), 24.7, Color32::WHITE);
            p.circle_filled(pos2(2420.3, 120.2), 24.7, Color32::WHITE);
            p.circle_filled(pos2(200.3, 115.0 + pass as f32), 8.0, Color32::RED);
        },
    );
    check("wide canvas", &g, &t);
    assert!(t.partial > 0);
}

/// What the demo does not do: an underlay, a texture that changes under the same shapes,
/// a layer scaled after tessellation, rotated and underlined text, an outline with a
/// corner sharp enough to stick out of its bounds, shapes that extend thousands of
/// pixels offscreen, and changes to the panel colour and the tessellation options
/// while every shape stays the same.
#[test]
fn odd_shapes_match_a_full_redraw() {
    let g = Geometry::from_cells(110, 40, 9, 18, 1.25);
    let mut texture = None;
    let mut pass = 0u32;
    let t = drive(
        g,
        400,
        4,
        // The underlay changes once, and is away for a while, when the panel colour shows
        // instead. In between, partial redraws copy from it.
        |frame| (!(80..200).contains(&frame)).then(|| Under::new(&g, (frame / 300) as u64)),
        |ui| {
            pass += 1;
            let ctx = ui.ctx().clone();
            let painter = ui.painter().clone();
            let slow = (pass / 4) as f32;

            // Both the tall background and the line extend well beyond the canvas.
            painter.rect_filled(
                Rect::from_min_max(pos2(12.0, -4500.0), pos2(46.0, 4500.0)),
                0.0,
                Color32::DARK_BLUE,
            );
            // This shares the background's full-redraw batch, but can change by itself.
            painter.rect_filled(
                Rect::from_min_size(pos2(700.0, 515.0), vec2(20.0, 20.0)),
                0.0,
                Color32::from_rgb(240, (pass / 4 * 5) as u8, 100),
            );
            painter
                .with_clip_rect(painter.clip_rect().shrink(1.0))
                .line_segment(
                    [pos2(-20_000.0, -4800.0), pos2(20_000.0, 5200.0)],
                    Stroke::new(2.0, Color32::LIGHT_GRAY),
                );

            let texture = texture.get_or_insert_with(|| {
                let image = ColorImage::filled([8, 8], Color32::RED);
                ctx.load_texture("odd", image, Default::default())
            });
            if pass.is_multiple_of(5) {
                let colour = Color32::from_rgb((pass * 9) as u8, 80, 200);
                texture.set(ColorImage::filled([8, 8], colour), Default::default());
            }
            painter.image(
                texture.id(),
                Rect::from_min_size(pos2(420.0, 300.0), vec2(120.0, 90.0)),
                Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)),
                Color32::WHITE,
            );

            // The corner at `tip` is a few degrees wide; the tip moves.
            let tip = pos2(300.0 + 40.0 * (slow * 0.7).sin(), 200.0);
            painter.add(Shape::closed_line(
                vec![pos2(200.0, 198.0), tip, pos2(200.0, 201.0)],
                Stroke::new(3.0, Color32::YELLOW),
            ));

            let galley = painter.layout_no_wrap(
                "rotated and underlined".into(),
                FontId::proportional(20.0),
                Color32::WHITE,
            );
            let text = TextShape::new(pos2(520.0, 60.0 + slow % 7.0), galley, Color32::WHITE)
                .with_angle(0.6)
                .with_underline(Stroke::new(4.0, Color32::RED));
            painter.add(text);

            let area = egui::Area::new(egui::Id::unique("scaled"))
                .fixed_pos(pos2(60.0, 220.0))
                .show(&ctx, |ui| {
                    ui.label(format!("scaled {}", pass / 6));
                    let _ = ui.button("a button");
                });
            let scale = 1.0 + 0.5 * ((pass / 3) % 4) as f32;
            ctx.transform_layer_shapes_after_rounding(
                area.response.layer_id,
                egui::emath::TSTransform::from_scaling(scale),
            );

            // Clipped by nothing, so that only the transform tells two passes apart.
            let layer = egui::LayerId::new(egui::Order::Tooltip, egui::Id::unique("unclipped"));
            let mut unclipped = ctx.layer_painter(layer);
            unclipped.set_clip_rect(Rect::EVERYTHING);
            unclipped.rect_filled(
                Rect::from_min_size(pos2(150.0, 60.0), vec2(40.0, 30.0)),
                3.0,
                Color32::LIGHT_BLUE,
            );
            ctx.transform_layer_shapes_after_rounding(
                layer,
                egui::emath::TSTransform::from_scaling(scale),
            );

            if pass == 120 {
                ctx.global_style_mut(|s| s.visuals.panel_fill = Color32::from_rgb(40, 20, 60));
            }
            if pass == 250 {
                ctx.tessellation_options_mut(|o| o.feathering_size_in_pixels = 4.0);
            }
        },
    );
    check("odd shapes", &g, &t);
    assert!(t.partial > 0 && t.partial < t.passes - t.skipped);
}
