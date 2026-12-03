//! CPU rasteriser: a thin wrapper over `hdrshot-egui-backend` (lib name
//! `egui_software_backend`) so it can be swapped later.

use std::time::Instant;

use egui_software_backend::{BufferMutRef, ColorFieldOrder, EguiSoftwareRender};

use crate::underlay::{UnderlayPixels, blit};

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
        let t0 = Instant::now();
        let prims = ctx.tessellate(std::mem::take(&mut out.shapes), out.pixels_per_point);
        let t1 = Instant::now();
        let mut t2 = t1;
        if self.w > 0 && self.h > 0 {
            match base {
                Some(u) => blit(&mut self.fb, self.w, self.h, u),
                None => self
                    .fb
                    .fill(ctx.global_style().visuals.panel_fill.to_array()),
            }
            t2 = Instant::now();
            let mut buf = BufferMutRef::new(&mut self.fb, self.w, self.h);
            // Applies textures_delta.set (incl. partial patches) before and .free after.
            self.sw
                .render(&mut buf, &prims, &out.textures_delta, out.pixels_per_point);
        }
        // hdrshot does not drain the delta; TexturesDelta's Drop debug-asserts otherwise.
        out.textures_delta.clear();
        let t3 = Instant::now();
        RasterTimes {
            tess_ms: ms(t1 - t0),
            copy_ms: ms(t2 - t1),
            raster_ms: ms(t3 - t2),
        }
    }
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
