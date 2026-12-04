//! The framebuffer with its tile grid, and the decision of how much of it a pass redraws.
//!
//! egui hands over every shape on every pass and says nothing about what changed.
//! `Canvas` keeps the shapes it last drew, compares the new ones with them, and redraws
//! only the tiles that a changed shape can reach.

use std::time::Instant;

use egui::epaint::{ClippedShape, Shape, TessellationOptions, Tessellator, TextShape};
use egui::{Rect, TextureId};
use etui_core::{Geometry, RenderStats};

use crate::damage::{DirtySet, PxRect, TileGrid};
use crate::raster::{Raster, edge_margin_px, has_loose_bounds, ms};
use crate::underlay::UnderlayPixels;

/// With more separate regions than this, one pass redraws their bounding box instead,
/// because each region costs a walk over all shapes.
const MAX_REGIONS: usize = 16;

/// Everything the pixels depend on. A difference in `shapes` redraws the tiles around
/// it, and a difference in anything else redraws the whole canvas.
struct Drawn {
    shapes: Vec<ClippedShape>,
    ppp: f32,
    underlay: Option<u64>,
    fill: [u8; 4],
    options: TessellationOptions,
}

pub struct Canvas {
    pub raster: Raster,
    pub grid: TileGrid,
    /// Tiles whose pixels changed and have not been sent yet.
    pub dirty: DirtySet,
    /// What the framebuffer shows, or `None` when it shows nothing valid.
    drawn: Option<Drawn>,
    /// Scratch space for the tiles this pass redraws.
    redraw: DirtySet,
    partial: bool,
    /// Threads that hash and write tiles, counting the calling one.
    threads: usize,
}

impl Default for Canvas {
    fn default() -> Self {
        Self::new()
    }
}

impl Canvas {
    pub fn new() -> Self {
        Self {
            raster: Raster::new(),
            grid: TileGrid::default(),
            dirty: DirtySet::default(),
            drawn: None,
            redraw: DirtySet::default(),
            partial: true,
            threads: 1,
        }
    }

    /// With `false`, every pass that changes anything redraws the whole canvas.
    pub fn with_partial(mut self, partial: bool) -> Self {
        self.partial = partial;
        self
    }

    /// Sets how many threads may hash the tiles, and how many the renderer may write them
    /// on. The default is 1. See `par::chunks`.
    pub fn with_threads(mut self, threads: usize) -> Self {
        self.threads = threads;
        self
    }

    pub fn threads(&self) -> usize {
        self.threads
    }

    /// A new, blank framebuffer for `geom`. Nothing is dirty until the next `paint`,
    /// which draws everything.
    pub fn resize(&mut self, geom: &Geometry, tile_px: u32) {
        self.raster
            .resize(geom.canvas_w as usize, geom.canvas_h as usize);
        self.grid = TileGrid::new(geom, tile_px);
        self.dirty = DirtySet::new(self.grid.tiles.len());
        self.redraw = DirtySet::new(self.grid.tiles.len());
        self.drawn = None;
    }

    /// How many tiles a canvas for `geom` has.
    pub fn tile_count(geom: &Geometry, tile_px: u32) -> usize {
        TileGrid::new(geom, tile_px).tiles.len()
    }

    /// Makes every tile dirty, whether or not its pixels change again.
    pub fn invalidate(&mut self) {
        self.grid.invalidate();
        self.dirty.mark_all();
    }

    /// Draws `out.shapes` over `base` (or the panel colour) and marks the tiles whose
    /// pixels changed as dirty. Consumes the shapes and `out.textures_delta`.
    ///
    /// A pass that cannot change a pixel does no raster and no hashing.
    pub fn paint(
        &mut self,
        ctx: &egui::Context,
        out: &mut egui::FullOutput,
        base: Option<&UnderlayPixels>,
    ) -> RenderStats {
        let t0 = Instant::now();
        let now = Drawn {
            shapes: std::mem::take(&mut out.shapes),
            ppp: out.pixels_per_point,
            underlay: base.map(|b| b.generation),
            fill: ctx.global_style().visuals.panel_fill.to_array(),
            options: ctx.tessellation_options(|o| *o),
        };
        let textures: Vec<TextureId> = out.textures_delta.set.keys().copied().collect();
        // Every solid shape and every glyph is drawn with the font atlas.
        let atlas_changed = textures.contains(&TextureId::default());
        self.redraw.clear();
        match &self.drawn {
            Some(was)
                if !atlas_changed
                    && was.ppp == now.ppp
                    && was.underlay == now.underlay
                    && was.fill == now.fill
                    && was.options == now.options =>
            {
                let mut mark = |s: &ClippedShape| {
                    if let Some(r) = reach(s, now.ppp, &now.options) {
                        self.grid.mark_px(r, &mut self.redraw);
                    }
                };
                changed_shapes(&was.shapes, &now.shapes, &mut mark);
                if !textures.is_empty() {
                    // The same shape shows a different picture.
                    now.shapes
                        .iter()
                        .filter(|s| uses_texture(&s.shape, &textures))
                        .for_each(&mut mark);
                }
                if !self.partial && (!self.redraw.is_empty() || !textures.is_empty()) {
                    self.redraw.mark_all();
                }
            }
            _ => self.redraw.mark_all(),
        }
        let mut stats = RenderStats {
            cmp_ms: ms(t0.elapsed()),
            redrawn: self.redraw.len(),
            ..Default::default()
        };
        if self.redraw.is_empty() && out.textures_delta.is_empty() {
            // `now.shapes` draws the same pixels as `drawn.shapes`: keep the old ones.
            stats.skipped = true;
            return stats;
        }
        let regions = self.grid.regions(&mut self.redraw, MAX_REGIONS);
        stats.redrawn = self.redraw.len();
        let t = self.raster.render_regions(
            ctx,
            &now.shapes,
            &mut out.textures_delta,
            now.ppp,
            base,
            &regions,
        );
        let (hash_ms, changed) = self.grid.update_marked(
            &self.redraw,
            self.raster.bytes(),
            &mut self.dirty,
            self.threads,
        );
        self.drawn = Some(now);
        stats.tess_ms = t.tess_ms;
        stats.copy_ms = t.copy_ms;
        stats.raster_ms = t.raster_ms;
        stats.hash_ms = hash_ms;
        stats.changed = changed;
        stats
    }
}

/// Calls `changed` for every shape of `old` and `new` that has no equal partner at the
/// same place in the paint order.
///
/// A pixel that none of these shapes reach is covered by the same shapes in the same
/// order in both lists, so it keeps its colour.
fn changed_shapes(
    old: &[ClippedShape],
    new: &[ClippedShape],
    changed: &mut impl FnMut(&ClippedShape),
) {
    let head = old.iter().zip(new).take_while(|(a, b)| same(a, b)).count();
    let (old, new) = (&old[head..], &new[head..]);
    let tail = old
        .iter()
        .rev()
        .zip(new.iter().rev())
        .take_while(|(a, b)| same(a, b))
        .count();
    let (old, new) = (&old[..old.len() - tail], &new[..new.len() - tail]);
    if old.len() == new.len() {
        // Nothing was added or removed here, so shapes still pair up by index.
        for (a, b) in old.iter().zip(new) {
            if !same(a, b) {
                changed(a);
                changed(b);
            }
        }
    } else {
        old.iter().chain(new).for_each(changed);
    }
}

fn same(a: &ClippedShape, b: &ClippedShape) -> bool {
    // Every field. A new one stops this from compiling.
    let ClippedShape {
        clip_rect,
        shape,
        transform_after_tessellation,
    } = a;
    *clip_rect == b.clip_rect
        && *transform_after_tessellation == b.transform_after_tessellation
        && same_shape(shape, &b.shape)
}

/// `a == b`, without comparing glyph by glyph the text that egui laid out once and
/// handed over again.
fn same_shape(a: &Shape, b: &Shape) -> bool {
    let (Shape::Text(ta), Shape::Text(tb)) = (a, b) else {
        return a == b;
    };
    if !std::sync::Arc::ptr_eq(&ta.galley, &tb.galley) {
        return a == b;
    }
    // Every field but the galley. A new one stops this from compiling.
    let TextShape {
        pos,
        galley: _,
        underline,
        fallback_color,
        override_text_color,
        opacity_factor,
        angle,
    } = ta;
    *pos == tb.pos
        && *underline == tb.underline
        && *fallback_color == tb.fallback_color
        && *override_text_color == tb.override_text_color
        && *opacity_factor == tb.opacity_factor
        && *angle == tb.angle
}

/// The canvas pixels `s` can colour, drawn at `ppp` with `options`. They may lie outside
/// the canvas.
pub fn reach(s: &ClippedShape, ppp: f32, options: &TessellationOptions) -> Option<PxRect> {
    let transform = s.transform_after_tessellation;
    if !transform.is_valid() {
        return None; // The tessellator draws nothing for it.
    }
    // The margin applies where the shape is tessellated, and again on the canvas for a
    // transform that scales it down.
    let margin = edge_margin_px(options) / ppp;
    let bounds = bounds(&s.shape, ppp, options).expand(margin);
    let r = s.clip_rect.intersect((transform * bounds).expand(margin)) * ppp;
    // Float-to-integer casts saturate, so a rectangle that runs to infinity is fine.
    // The canvas edge is applied by `TileGrid::mark_px`.
    let px = |v: f32| v.max(0.0) as usize;
    let r = PxRect {
        x0: px(r.min.x.floor()),
        y0: px(r.min.y.floor()),
        x1: px(r.max.x.ceil()),
        y1: px(r.max.y.ceil()),
    };
    (r.x0 < r.x1 && r.y0 < r.y1).then_some(r)
}

/// A rectangle (in points) that holds everything the tessellator draws for `shape`.
fn bounds(shape: &Shape, ppp: f32, options: &TessellationOptions) -> Rect {
    match shape {
        Shape::Vec(shapes) => shapes
            .iter()
            .fold(Rect::NOTHING, |r, s| r.union(bounds(s, ppp, options))),
        // No rectangle egui offers holds these, so look at the triangles themselves.
        s if has_loose_bounds(s) => {
            let options = TessellationOptions {
                coarse_tessellation_culling: false,
                ..*options
            };
            let mut mesh = egui::Mesh::default();
            // An outline uses neither the font atlas nor the prepared discs.
            Tessellator::new(ppp, options, [1, 1], Vec::new())
                .tessellate_shape(s.clone(), &mut mesh);
            mesh.calc_bounds()
        }
        Shape::Text(t) => {
            // Row by row, as the tessellator places them. The galley's own bounds miss
            // the selection highlight, which egui adds to the rows after layout.
            let rot = egui::emath::Rot2::from_angle(t.angle);
            let rows = t.galley.rows.iter().fold(Rect::NOTHING, |r, row| {
                let at = t.pos.to_vec2() + rot * row.pos.to_vec2();
                r.union(row.visuals.mesh_bounds.rotate_bb(rot).translate(at))
            });
            // The underline runs along the bottom edge of each row's bounds.
            rows.union(t.visual_bounding_rect())
                .expand(t.underline.width)
        }
        // The rectangles the tessellator itself culls these with.
        other => other.visual_bounding_rect(),
    }
}

fn uses_texture(shape: &Shape, ids: &[TextureId]) -> bool {
    match shape {
        Shape::Vec(shapes) => shapes.iter().any(|s| uses_texture(s, ids)),
        other => ids.contains(&other.texture_id()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Color32, pos2, vec2};

    /// A shape that is told apart by `x`.
    fn shape(x: f32) -> ClippedShape {
        let rect = Rect::from_min_size(pos2(x, 0.0), vec2(1.0, 1.0));
        ClippedShape::new(Rect::EVERYTHING, Shape::rect_filled(rect, 0, Color32::RED))
    }

    /// The `x` of every shape reported as changed between the two lists.
    fn changed(old: &[f32], new: &[f32]) -> Vec<f32> {
        let list = |xs: &[f32]| xs.iter().map(|&x| shape(x)).collect::<Vec<_>>();
        let mut out = Vec::new();
        changed_shapes(&list(old), &list(new), &mut |s| {
            out.push(s.shape.visual_bounding_rect().min.x);
        });
        out
    }

    #[test]
    fn changed_shapes_pairs_shapes_by_their_place() {
        let none: [f32; 0] = [];
        assert_eq!(changed(&[1., 2., 3.], &[1., 2., 3.]), none);
        // One replaced: the old one and the new one.
        assert_eq!(changed(&[1., 2., 3., 4.], &[1., 9., 3., 4.]), [2., 9.]);
        // Two replaced: what lies between them is left alone.
        assert_eq!(
            changed(&[1., 2., 3., 4., 5.], &[1., 8., 3., 9., 5.]),
            [2., 8., 4., 9.]
        );
        // One added or removed (a text cursor blinking): only that one.
        assert_eq!(changed(&[1., 2., 3.], &[1., 2., 7., 3.]), [7.]);
        assert_eq!(changed(&[1., 2., 7., 3.], &[1., 2., 3.]), [7.]);
        // Added at the end (a tooltip), and to nothing.
        assert_eq!(changed(&[1., 2.], &[1., 2., 5., 6.]), [5., 6.]);
        assert_eq!(changed(&[], &[4.]), [4.]);
        // One added and another replaced: everything from the first to the last.
        assert_eq!(
            changed(&[1., 2., 3., 4.], &[1., 7., 2., 3., 9.]),
            [2., 3., 4., 7., 2., 3., 9.]
        );
    }
}
