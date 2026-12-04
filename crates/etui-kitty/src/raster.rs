//! The CPU rasteriser. It wraps `hdrshot-egui-backend` (library name
//! `egui_software_backend`), so that another backend can replace it later.

use std::time::Instant;

use egui::epaint::{ClippedPrimitive, ClippedShape, Primitive, Shape, TessellationOptions};
use egui::{Mesh, Rect, pos2};
use egui_software_backend::{BufferMutRef, ColorFieldOrder, EguiSoftwareRender};

use crate::clip::clip_mesh;
use crate::damage::PxRect;
use crate::underlay::{UnderlayPixels, blit_rect};

#[derive(Clone, Copy, Debug, Default)]
pub struct RasterTimes {
    pub tess_ms: f64,
    /// Filling the framebuffer: the underlay blit, or the panel colour.
    pub copy_ms: f64,
    pub raster_ms: f64,
}

pub struct Raster {
    sw: EguiSoftwareRender,
    /// Opaque premultiplied RGBA in gamma space, which is what kitty's `f=32` takes.
    pub fb: Vec<[u8; 4]>,
    pub w: usize,
    pub h: usize,
}

impl Default for Raster {
    fn default() -> Self {
        Self::new()
    }
}

impl Raster {
    pub fn new() -> Self {
        Self {
            // The primitive cache is slower for egui's few large primitives, and its
            // tile re-compositing can leave stale pixels when windows reorder.
            sw: EguiSoftwareRender::new(ColorFieldOrder::Rgba).with_caching(false),
            fb: Vec::new(),
            w: 0,
            h: 0,
        }
    }

    pub fn resize(&mut self, w: usize, h: usize) {
        self.w = w;
        self.h = h;
        self.fb = vec![[0, 0, 0, 255]; w * h];
    }

    pub fn bytes(&self) -> &[u8] {
        self.fb.as_flattened()
    }

    /// Tessellates `out.shapes`, rasterises them over the panel colour and consumes
    /// `out.textures_delta`. Returns `(tessellate_ms, raster_ms)`.
    pub fn render(&mut self, ctx: &egui::Context, out: &mut egui::FullOutput) -> (f64, f64) {
        let t = self.render_over(ctx, out, None);
        (t.tess_ms, t.copy_ms + t.raster_ms)
    }

    /// Like `render`, but over `base` (an app's opaque pixels) instead of the panel colour.
    /// egui's premultiplied colours blend over it as `src + dst·(1−αs)`.
    pub fn render_over(
        &mut self,
        ctx: &egui::Context,
        out: &mut egui::FullOutput,
        base: Option<&UnderlayPixels>,
    ) -> RasterTimes {
        let shapes = std::mem::take(&mut out.shapes);
        let all = PxRect {
            x0: 0,
            y0: 0,
            x1: self.w,
            y1: self.h,
        };
        self.render_regions(
            ctx,
            &shapes,
            &mut out.textures_delta,
            out.pixels_per_point,
            base,
            &[all],
        )
    }

    /// Draws `shapes` again inside `regions` and leaves every other pixel as it is.
    /// `regions` must not overlap. Applies and clears `textures_delta`.
    ///
    /// Interpolation rounding and clipping can change a few pixels compared with a full
    /// redraw.
    pub fn render_regions(
        &mut self,
        ctx: &egui::Context,
        shapes: &[ClippedShape],
        textures_delta: &mut egui::TexturesDelta,
        ppp: f32,
        base: Option<&UnderlayPixels>,
        regions: &[PxRect],
    ) -> RasterTimes {
        let mut times = RasterTimes::default();
        if self.w == 0 || self.h == 0 {
            // hdrshot does not drain the delta, and TexturesDelta's Drop debug-asserts on
            // one that is not empty.
            textures_delta.clear();
            return times;
        }
        let fill = ctx.global_style().visuals.panel_fill.to_array();
        let margin = ctx.tessellation_options(edge_margin_px);
        let mut prims = Vec::new();
        for &r in regions {
            let t0 = Instant::now();
            match base {
                Some(u) => blit_rect(&mut self.fb, self.w, u, r),
                None => {
                    for y in r.y0..r.y1 {
                        self.fb[y * self.w + r.x0..y * self.w + r.x1].fill(fill);
                    }
                }
            }
            let t1 = Instant::now();
            // The tessellator leaves out what cannot reach a shape's clip rectangle, so
            // narrowing that to the region skips everything outside it. The margin keeps
            // shapes whose anti-aliased edge starts just outside. It is measured in the
            // pixels the shape is tessellated in, which a transform may enlarge.
            let region = Rect::from_min_max(
                pos2(r.x0 as f32, r.y0 as f32),
                pos2(r.x1 as f32, r.y1 as f32),
            );
            let mut list = Vec::new();
            for s in shapes {
                let scale = s.transform_after_tessellation.scaling.max(1.0);
                let reach = region.expand(margin * scale) / ppp;
                let narrowed = s.clip_rect.intersect(reach);
                if narrowed.is_positive() {
                    add_narrowed(&mut list, &s.shape, s, narrowed);
                }
            }
            for mut prim in ctx.tessellate(list, ppp) {
                let Some(draw) = clip_to(prim.clip_rect, r, ppp) else {
                    continue;
                };
                if let Primitive::Mesh(mesh) = &prim.primitive {
                    let size = (mesh.calc_bounds() * ppp).size().max_elem();
                    if !size.is_finite() || size > MAX_MESH_PX as f32 {
                        self.clip_large(mesh, draw, ppp, &mut prims);
                        continue;
                    }
                }
                prim.clip_rect = pixel_clip(draw, ppp);
                prims.push(prim);
            }
            times.copy_ms += ms(t1 - t0);
            times.tess_ms += ms(t1.elapsed());
        }
        let t2 = Instant::now();
        let mut buf = BufferMutRef::new(&mut self.fb, self.w, self.h);
        // This applies `textures_delta.set`, including partial patches, before it draws,
        // and `textures_delta.free` after.
        self.sw.render(&mut buf, &prims, textures_delta, ppp);
        textures_delta.clear();
        times.raster_ms = ms(t2.elapsed());
        times
    }

    fn clip_large(&self, mesh: &Mesh, draw: PxRect, ppp: f32, out: &mut Vec<ClippedPrimitive>) {
        // Anchor the clip rectangles to the canvas, so that damage regions share their
        // boundaries. The rasteriser quantises new vertices independently, which can shift
        // hard edges by a pixel.
        let start = |x| x / CLIP_SPAN_PX * CLIP_SPAN_PX;
        for y in (start(draw.y0)..draw.y1).step_by(CLIP_SPAN_PX) {
            for x in (start(draw.x0)..draw.x1).step_by(CLIP_SPAN_PX) {
                let end_x = (x + CLIP_SPAN_PX).min(self.w);
                let end_y = (y + CLIP_SPAN_PX).min(self.h);
                let rect =
                    Rect::from_min_max(pos2(x as f32, y as f32), pos2(end_x as f32, end_y as f32));
                let clipped = clip_mesh(mesh, rect.expand(1.0), ppp);
                if !clipped.indices.is_empty() {
                    let piece = PxRect {
                        x0: x.max(draw.x0),
                        y0: y.max(draw.y0),
                        x1: end_x.min(draw.x1),
                        y1: end_y.min(draw.y1),
                    };
                    out.push(ClippedPrimitive {
                        clip_rect: pixel_clip(piece, ppp),
                        primitive: Primitive::Mesh(clipped),
                    });
                }
            }
        }
    }
}

/// The backend uses eight subpixel bits up to this mesh size, then drops to two.
const MAX_MESH_PX: usize = 4096;
/// Four pixels less, which leaves a pixel beyond each drawn edge and room for rounding
/// through egui points.
const CLIP_SPAN_PX: usize = MAX_MESH_PX - 4;

/// How far past its bounds a shape may colour pixels, in the pixels it is tessellated in.
/// Anti-aliasing fades out over half the feathering size beyond an edge, and snapping to
/// the pixel grid moves an edge by up to half a pixel. The margin is twice their sum, to
/// be safe.
pub(crate) fn edge_margin_px(options: &TessellationOptions) -> f32 {
    let feathering = if options.feathering {
        options.feathering_size_in_pixels
    } else {
        0.0
    };
    1.0 + feathering.max(0.0)
}

/// True for the shapes that egui draws as an outline with mitred corners. A sharp corner
/// of a closed outline reaches past the shape's `visual_bounding_rect`, further the
/// sharper it is, and the tessellator culls with that rectangle.
pub(crate) fn has_loose_bounds(shape: &Shape) -> bool {
    matches!(
        shape,
        Shape::Path(_) | Shape::Band(_) | Shape::QuadraticBezier(_) | Shape::CubicBezier(_)
    )
}

/// Adds `shape`, which belongs to `of`, with the clip rectangle `narrowed` to a region.
fn add_narrowed(list: &mut Vec<ClippedShape>, shape: &Shape, of: &ClippedShape, narrowed: Rect) {
    match shape {
        // Taken apart as the tessellator would, so that each member gets its own clip.
        Shape::Vec(shapes) => shapes
            .iter()
            .for_each(|s| add_narrowed(list, s, of, narrowed)),
        _ => list.push(ClippedShape {
            // A shape with loose bounds keeps the clip rectangle that a full redraw
            // culls it with, and the rasteriser still clips it to the region.
            clip_rect: if has_loose_bounds(shape) {
                of.clip_rect
            } else {
                narrowed
            },
            shape: shape.clone(),
            transform_after_tessellation: of.transform_after_tessellation,
        }),
    }
}

/// The pixels of `r` that the rasteriser would draw for a given clip in points.
fn clip_to(clip: Rect, r: PxRect, ppp: f32) -> Option<PxRect> {
    // Round as the rasteriser does, outwards to whole pixels.
    let px = |v: f32| (v * ppp).clamp(0.0, 1e9);
    let x0 = (px(clip.min.x) as usize).max(r.x0);
    let y0 = (px(clip.min.y) as usize).max(r.y0);
    let x1 = (px(clip.max.x).ceil() as usize).min(r.x1);
    let y1 = (px(clip.max.y).ceil() as usize).min(r.y1);
    (x0 < x1 && y0 < y1).then_some(PxRect { x0, y0, x1, y1 })
}

fn pixel_clip(r: PxRect, ppp: f32) -> Rect {
    // Half a pixel inside each edge, so that rounding gives these pixels again whatever
    // the division and the rasteriser's multiplication by `ppp` lose.
    Rect::from_min_max(
        pos2(r.x0 as f32 + 0.5, r.y0 as f32 + 0.5),
        pos2(r.x1 as f32 - 0.5, r.y1 as f32 - 0.5),
    ) / ppp
}

pub fn ms(d: std::time::Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Align2, Color32, FontId, Pos2, Rangef, RawInput, Rect, Stroke, ViewportId, vec2};

    fn run(
        ctx: &egui::Context,
        w: usize,
        h: usize,
        paint: impl Fn(&egui::Painter),
    ) -> egui::FullOutput {
        let mut raw = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(w as f32, h as f32))),
            ..Default::default()
        };
        raw.viewports
            .get_mut(&ViewportId::ROOT)
            .unwrap()
            .native_pixels_per_point = Some(1.0);
        ctx.run_ui(raw, |ui| paint(ui.painter()))
    }

    #[test]
    fn underlay_blend() {
        let (w, h) = (40usize, 30usize);
        let ctx = egui::Context::default();
        let mut raster = Raster::new();
        raster.resize(w, h);
        let rgba: Vec<u8> = (0..w * h).flat_map(|_| [10, 20, 30, 255]).collect();
        let base = UnderlayPixels {
            x: 0,
            y: 0,
            w: w as u32,
            h: h as u32,
            rgba: &rgba,
            outside: [0, 0, 0, 255],
            generation: 1,
        };
        let mut out = run(&ctx, w, h, |p| {
            p.rect_filled(
                Rect::from_min_max(Pos2::new(5.0, 5.0), Pos2::new(20.0, 20.0)),
                0.0,
                Color32::from_rgba_premultiplied(100, 0, 0, 128),
            );
        });
        raster.render_over(&ctx, &mut out, Some(&base));
        let px = raster.fb[10 * w + 10];
        let want = [100 + 10 * 127 / 255, 20 * 127 / 255, 30 * 127 / 255, 255];
        for k in 0..4 {
            assert!(
                (i32::from(px[k]) - want[k]).abs() <= 1,
                "{px:?} vs {want:?}"
            );
        }
        // Outside the rect the underlay shows as it is.
        assert_eq!(raster.fb[25 * w + 30], [10, 20, 30, 255]);
    }

    #[test]
    fn solid_rect() {
        let (w, h) = (100usize, 80usize);
        let ctx = egui::Context::default();
        let mut raster = Raster::new();
        raster.resize(w, h);
        let mut raw = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(w as f32, h as f32))),
            ..Default::default()
        };
        raw.viewports
            .get_mut(&ViewportId::ROOT)
            .unwrap()
            .native_pixels_per_point = Some(1.0);
        let mut out = ctx.run_ui(raw, |ui| {
            ui.painter().rect_filled(
                Rect::from_min_max(Pos2::new(10.0, 10.0), Pos2::new(50.0, 50.0)),
                0.0,
                Color32::RED,
            );
        });
        raster.render(&ctx, &mut out);
        assert_eq!(raster.fb[30 * w + 30], [255, 0, 0, 255]);
        assert!(out.textures_delta.is_empty());
    }

    #[test]
    fn tall_rectangle_and_its_neighbour_are_drawn() {
        let (w, h) = (100, 80);
        let ctx = egui::Context::default();
        let mut raster = Raster::new();
        raster.resize(w, h);
        let mut out = run(&ctx, w, h, |p| {
            p.rect_filled(
                Rect::from_min_max(pos2(10.0, -4500.0), pos2(50.0, 4500.0)),
                0.0,
                Color32::RED,
            );
            p.rect_filled(
                Rect::from_min_max(pos2(60.0, 10.0), pos2(90.0, 40.0)),
                0.0,
                Color32::GREEN,
            );
        });
        raster.render(&ctx, &mut out);
        assert_eq!(raster.fb[30 * w + 30], Color32::RED.to_array());
        assert_eq!(raster.fb[30 * w + 70], Color32::GREEN.to_array());
    }

    #[test]
    fn rectangle_batched_with_infinite_line_is_drawn() {
        let (w, h) = (100, 80);
        let ctx = egui::Context::default();
        let mut raster = Raster::new();
        raster.resize(w, h);
        let mut out = run(&ctx, w, h, |p| {
            p.hline(Rangef::EVERYTHING, 50.0, Stroke::new(1.0, Color32::RED));
            p.rect_filled(
                Rect::from_min_max(pos2(60.0, 10.0), pos2(90.0, 40.0)),
                0.0,
                Color32::GREEN,
            );
        });
        raster.render(&ctx, &mut out);
        assert_eq!(raster.fb[30 * w + 70], Color32::GREEN.to_array());
    }

    #[test]
    fn line_crossing_the_canvas_with_distant_endpoints_is_drawn() {
        let (w, h) = (5200, 100);
        let ctx = egui::Context::default();
        let mut raster = Raster::new();
        raster.resize(w, h);
        let mut out = run(&ctx, w, h, |p| {
            p.line_segment(
                [pos2(-20_000.0, -160.0), pos2(25_200.0, 292.0)],
                Stroke::new(4.0, Color32::GREEN),
            );
        });
        raster.render(&ctx, &mut out);
        // The middle samples straddle the split between raster rectangles.
        for (x, y) in [(10, 40), (4091, 81), (4092, 81), (5190, 92)] {
            assert_eq!(raster.fb[y * w + x], Color32::GREEN.to_array());
        }
    }

    #[test]
    fn clipping_preserves_text_and_antialiased_edges() {
        let (w, h) = (160, 100);
        let ctx = egui::Context::default();
        let mut out = run(&ctx, w, h, |p| {
            p.text(
                pos2(31.0, 10.0),
                Align2::LEFT_TOP,
                "Clipped text",
                FontId::proportional(27.0),
                Color32::WHITE,
            );
            p.line_segment(
                [pos2(-1940.0, 29.0), pos2(2050.0, 90.0)],
                Stroke::new(4.0, Color32::LIGHT_GREEN),
            );
        });
        let ppp = out.pixels_per_point;
        let mut prims = ctx.tessellate(out.shapes, ppp);
        assert_eq!(prims.len(), 1);
        let Primitive::Mesh(src) = prims.pop().unwrap().primitive else {
            panic!("expected a mesh");
        };
        let bounds = src.calc_bounds() * ppp;
        assert!((3900.0..=4096.0).contains(&bounds.width()));

        let r = PxRect {
            x0: 40,
            y0: 21,
            x1: 110,
            y1: 85,
        };
        let rect = Rect::from_min_max(pos2(39.0, 20.0), pos2(111.0, 86.0));
        let clipped = clip_mesh(&src, rect, ppp);
        assert!(rect.contains_rect(clipped.calc_bounds() * ppp));
        assert!(!clipped.indices.is_empty());

        let fill = ctx.global_style().visuals.panel_fill.to_array();
        let draw = |mesh, clip_rect| {
            let mut fb = vec![fill; w * h];
            EguiSoftwareRender::new(ColorFieldOrder::Rgba)
                .with_caching(false)
                .render(
                    &mut BufferMutRef::new(&mut fb, w, h),
                    &[ClippedPrimitive {
                        clip_rect,
                        primitive: Primitive::Mesh(mesh),
                    }],
                    &out.textures_delta,
                    ppp,
                );
            fb
        };
        let reference = draw(src, Rect::EVERYTHING);
        let actual = draw(clipped, pixel_clip(r, ppp));
        out.textures_delta.clear();

        for rows in [r.y0..45, 50..r.y1] {
            assert!(
                rows.into_iter()
                    .any(|y| reference[y * w + r.x0..y * w + r.x1]
                        .iter()
                        .any(|&pixel| pixel != fill)),
                "the reference must contain both text and line pixels"
            );
        }
        for y in r.y0..r.y1 {
            for x in r.x0..r.x1 {
                let a = actual[y * w + x];
                let b = reference[y * w + x];
                assert!(
                    a.into_iter().zip(b).all(|(a, b)| a.abs_diff(b) <= 2),
                    "pixel ({x}, {y}): {a:?} vs {b:?}"
                );
            }
        }
    }
}
