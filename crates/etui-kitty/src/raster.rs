//! CPU rasteriser: a thin wrapper over `hdrshot-egui-backend` (lib name
//! `egui_software_backend`) so it can be swapped later.

use std::time::Instant;

use egui::epaint::{ClippedShape, Shape, TessellationOptions};
use egui::{Rect, pos2};
use egui_software_backend::{BufferMutRef, ColorFieldOrder, EguiSoftwareRender};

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
    /// Opaque premultiplied RGBA in gamma space; goes straight to kitty `f=32`.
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
    /// Inside a region the result is what drawing the whole canvas would give there (to
    /// within rounding of interpolated colours along the region's edge).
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
            // hdrshot does not drain the delta; TexturesDelta's Drop debug-asserts otherwise.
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
            // shapes whose anti-aliased edge starts just outside; it is in the pixels the
            // shape is tessellated in, which a transform may enlarge.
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
                if clip_to(&mut prim.clip_rect, r, ppp) {
                    prims.push(prim);
                }
            }
            times.copy_ms += ms(t1 - t0);
            times.tess_ms += ms(t1.elapsed());
        }
        let t2 = Instant::now();
        let mut buf = BufferMutRef::new(&mut self.fb, self.w, self.h);
        // Applies textures_delta.set (incl. partial patches) before and .free after.
        self.sw.render(&mut buf, &prims, textures_delta, ppp);
        textures_delta.clear();
        times.raster_ms = ms(t2.elapsed());
        times
    }
}

/// How far past its bounds a shape may colour pixels, in the pixels it is tessellated in:
/// anti-aliasing fades out over half the feathering size beyond an edge, and snapping to
/// the pixel grid moves an edge by up to half a pixel. Twice that, to be safe.
pub(crate) fn edge_margin_px(options: &TessellationOptions) -> f32 {
    let feathering = if options.feathering {
        options.feathering_size_in_pixels
    } else {
        0.0
    };
    1.0 + feathering.max(0.0)
}

/// Shapes that egui draws as an outline with mitred corners. A very sharp corner of a
/// closed outline sticks out arbitrarily far past the shape's `visual_bounding_rect`,
/// and that is what the tessellator culls with.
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
            // culls it with; the rasteriser still clips it to the region.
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

/// Narrows `clip` (in points) to exactly the pixels of `r` that the rasteriser would draw
/// for it. False when there are none.
fn clip_to(clip: &mut Rect, r: PxRect, ppp: f32) -> bool {
    // The rasteriser's own rounding: whole pixels, outwards.
    let px = |v: f32| (v * ppp).clamp(0.0, 1e9);
    let x0 = (px(clip.min.x) as usize).max(r.x0);
    let y0 = (px(clip.min.y) as usize).max(r.y0);
    let x1 = (px(clip.max.x).ceil() as usize).min(r.x1);
    let y1 = (px(clip.max.y).ceil() as usize).min(r.y1);
    if x0 >= x1 || y0 >= y1 {
        return false;
    }
    // Half a pixel inside each edge, so that rounding gives these pixels again whatever
    // the division and the rasteriser's multiplication by `ppp` lose.
    *clip = Rect::from_min_max(
        pos2(x0 as f32 + 0.5, y0 as f32 + 0.5),
        pos2(x1 as f32 - 0.5, y1 as f32 - 0.5),
    ) / ppp;
    true
}

pub fn ms(d: std::time::Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Color32, Pos2, RawInput, Rect, ViewportId, vec2};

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
}
