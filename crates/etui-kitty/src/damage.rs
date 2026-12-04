//! Cell-aligned tiles, each with an xxh3 hash, and a `DirtySet` that accumulates until the
//! next encode.
//!
//! The same grid is the unit of redrawing: a pass marks the tiles its changes can reach,
//! and only those are rasterised and hashed again.

use std::time::Instant;

use etui_core::Geometry;
use xxhash_rust::xxh3::Xxh3;

#[derive(Clone, Debug)]
pub struct Tile {
    /// The kitty image id, which is the tile index plus 1.
    pub id: u32,
    /// Top-left cell (0-based).
    pub cell_col: u32,
    pub cell_row: u32,
    /// Pixel rect in the canvas.
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
    pub hash: u64,
}

/// A rectangle of canvas pixels, `x0..x1` by `y0..y1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PxRect {
    pub x0: usize,
    pub y0: usize,
    pub x1: usize,
    pub y1: usize,
}

#[derive(Clone, Debug, Default)]
pub struct TileGrid {
    /// Row by row: tile `(tx, ty)` is `tiles[ty * nx + tx]`.
    pub tiles: Vec<Tile>,
    /// Tile size in cells.
    pub tile_cols: u32,
    pub tile_rows: u32,
    /// Tiles per row and per column.
    pub nx: usize,
    pub ny: usize,
    /// Size in pixels of a tile that is not cut off by the canvas edge.
    pub tile_w: usize,
    pub tile_h: usize,
    /// Canvas width in pixels (the framebuffer stride).
    pub stride: usize,
}

#[derive(Clone, Debug, Default)]
pub struct DirtySet {
    bits: Vec<bool>,
    count: usize,
}

impl DirtySet {
    pub fn new(n: usize) -> Self {
        Self {
            bits: vec![false; n],
            count: 0,
        }
    }
    pub fn mark(&mut self, i: usize) {
        if !self.bits[i] {
            self.bits[i] = true;
            self.count += 1;
        }
    }
    pub fn mark_all(&mut self) {
        self.bits.fill(true);
        self.count = self.bits.len();
    }
    pub fn contains(&self, i: usize) -> bool {
        self.bits[i]
    }
    pub fn clear(&mut self) {
        self.bits.fill(false);
        self.count = 0;
    }
    /// Marked indices in order.
    pub fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.bits.len()).filter(|&i| self.bits[i])
    }
    pub fn len(&self) -> usize {
        self.count
    }
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }
    /// Returns the dirty indices in order and clears the set.
    pub fn take(&mut self) -> Vec<usize> {
        let v = self.iter().collect();
        self.clear();
        v
    }
}

impl TileGrid {
    pub fn new(g: &Geometry, target_px: u32) -> Self {
        let tile_cols = ((target_px as f32 / g.cell_w as f32).round() as u32).max(1);
        let tile_rows = ((target_px as f32 / g.cell_h as f32).round() as u32).max(1);
        let mut tiles = Vec::new();
        for row in (0..g.rows).step_by(tile_rows as usize) {
            for col in (0..g.cols).step_by(tile_cols as usize) {
                let wc = tile_cols.min(g.cols - col);
                let hc = tile_rows.min(g.rows - row);
                tiles.push(Tile {
                    id: tiles.len() as u32 + 1,
                    cell_col: col,
                    cell_row: row,
                    x: (col * g.cell_w) as usize,
                    y: (row * g.cell_h) as usize,
                    w: (wc * g.cell_w) as usize,
                    h: (hc * g.cell_h) as usize,
                    hash: 0,
                });
            }
        }
        Self {
            tiles,
            tile_cols,
            tile_rows,
            nx: g.cols.div_ceil(tile_cols) as usize,
            ny: g.rows.div_ceil(tile_rows) as usize,
            tile_w: (tile_cols * g.cell_w) as usize,
            tile_h: (tile_rows * g.cell_h) as usize,
            stride: g.canvas_w as usize,
        }
    }

    /// Re-hashes the tiles in `which` of `fb` (RGBA bytes) on up to `threads` threads, then
    /// compares them on this one and marks the changed ones dirty. The other tiles are
    /// known not to have changed. Returns `(hash_ms, changed)`.
    pub fn update_marked(
        &mut self,
        which: &DirtySet,
        fb: &[u8],
        dirty: &mut DirtySet,
        threads: usize,
    ) -> (f64, usize) {
        let t = Instant::now();
        let which: Vec<usize> = which.iter().collect();
        let (tiles, stride) = (&self.tiles, self.stride);
        let hashes = crate::par::chunks(&which, threads, |part| {
            part.iter()
                .map(|&i| {
                    let tile = &tiles[i];
                    let mut st = Xxh3::new();
                    for y in tile.y..tile.y + tile.h {
                        let start = (y * stride + tile.x) * 4;
                        st.update(&fb[start..start + tile.w * 4]);
                    }
                    st.digest()
                })
                .collect::<Vec<u64>>()
        });
        let mut changed = 0;
        for (i, h) in which.into_iter().zip(hashes.into_iter().flatten()) {
            let tile = &mut self.tiles[i];
            if h != tile.hash {
                tile.hash = h;
                dirty.mark(i);
                changed += 1;
            }
        }
        (t.elapsed().as_secs_f64() * 1e3, changed)
    }

    /// Marks every tile that `r` touches.
    pub fn mark_px(&self, r: PxRect, set: &mut DirtySet) {
        if r.x0 >= r.x1 || r.y0 >= r.y1 || self.tiles.is_empty() {
            return;
        }
        let tx1 = ((r.x1 - 1) / self.tile_w).min(self.nx - 1);
        let ty1 = ((r.y1 - 1) / self.tile_h).min(self.ny - 1);
        for ty in r.y0 / self.tile_h..=ty1 {
            for tx in r.x0 / self.tile_w..=tx1 {
                set.mark(ty * self.nx + tx);
            }
        }
    }

    /// The marked tiles as rectangles that do not overlap. With more than `max` of them,
    /// `set` grows to its bounding box and that one rectangle is returned.
    pub fn regions(&self, set: &mut DirtySet, max: usize) -> Vec<PxRect> {
        let (nx, ny) = (self.nx, self.ny);
        let px = |tx0: usize, ty0: usize, tx1: usize, ty1: usize| {
            let (a, b) = (&self.tiles[ty0 * nx + tx0], &self.tiles[ty1 * nx + tx1]);
            PxRect {
                x0: a.x,
                y0: a.y,
                x1: b.x + b.w,
                y1: b.y + b.h,
            }
        };
        let mut out = Vec::new();
        let mut taken = vec![false; nx * ny];
        // Bounding box in tiles: (tx0, ty0, tx1, ty1), inclusive.
        let mut bbox = (nx, ny, 0, 0);
        for ty in 0..ny {
            for tx in 0..nx {
                let free = |x: usize, y: usize| set.contains(y * nx + x) && !taken[y * nx + x];
                if !free(tx, ty) {
                    continue;
                }
                // Grow right, then down for as long as the whole run is marked.
                let mut x1 = tx;
                while x1 + 1 < nx && free(x1 + 1, ty) {
                    x1 += 1;
                }
                let mut y1 = ty;
                while y1 + 1 < ny && (tx..=x1).all(|x| free(x, y1 + 1)) {
                    y1 += 1;
                }
                for y in ty..=y1 {
                    taken[y * nx + tx..=y * nx + x1].fill(true);
                }
                bbox = (
                    bbox.0.min(tx),
                    bbox.1.min(ty),
                    bbox.2.max(x1),
                    bbox.3.max(y1),
                );
                out.push(px(tx, ty, x1, y1));
            }
        }
        if out.len() > max {
            let (tx0, ty0, tx1, ty1) = bbox;
            for ty in ty0..=ty1 {
                for tx in tx0..=tx1 {
                    set.mark(ty * nx + tx);
                }
            }
            return vec![px(tx0, ty0, tx1, ty1)];
        }
        out
    }

    /// Forgets all hashes, so that `update_marked` marks every tile it hashes next as
    /// dirty.
    pub fn invalidate(&mut self) {
        for t in &mut self.tiles {
            t.hash = 0;
        }
    }

    /// Copies tile `i`'s rows out of `fb` into `out` (cleared first), tightly packed.
    pub fn copy_tile(&self, i: usize, fb: &[u8], out: &mut Vec<u8>) {
        let t = &self.tiles[i];
        out.clear();
        out.reserve(t.w * t.h * 4);
        for y in t.y..t.y + t.h {
            let start = (y * self.stride + t.x) * 4;
            out.extend_from_slice(&fb[start..start + t.w * 4]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl TileGrid {
        fn update(&mut self, fb: &[u8], dirty: &mut DirtySet) -> (f64, usize) {
            let mut all = DirtySet::new(self.tiles.len());
            all.mark_all();
            self.update_marked(&all, fb, dirty, 1)
        }
    }

    fn geom() -> Geometry {
        Geometry::from_cells(128, 42, 10, 19, 19.0 / 17.0)
    }

    #[test]
    fn grid_1280x798() {
        let g = TileGrid::new(&geom(), 128);
        assert_eq!((g.tile_cols, g.tile_rows), (13, 7));
        assert_eq!(g.tiles.len(), 60);
        assert_eq!((g.tiles[0].w, g.tiles[0].h), (130, 133));
        // Last column is clipped to the 11 remaining cells; last row is a full 7 cells.
        let last = g.tiles.last().unwrap();
        assert_eq!((last.x, last.w), (1170, 110));
        assert_eq!((last.y, last.h), (665, 133));
        assert_eq!(last.y + last.h, 798);
        let area: usize = g.tiles.iter().map(|t| t.w * t.h).sum();
        assert_eq!(area, 1280 * 798);
    }

    #[test]
    fn one_pixel_one_tile() {
        let mut g = TileGrid::new(&geom(), 128);
        let mut fb = vec![30u8; 1280 * 798 * 4];
        let mut d = DirtySet::new(g.tiles.len());
        let (_, changed) = g.update(&fb, &mut d);
        assert_eq!(changed, 60);
        assert_eq!(d.take().len(), 60);
        fb[(500 * 1280 + 700) * 4] = 255;
        let (_, changed) = g.update(&fb, &mut d);
        assert_eq!(changed, 1);
        let dirty = d.take();
        assert_eq!(dirty.len(), 1);
        let t = &g.tiles[dirty[0]];
        assert!(t.x <= 700 && 700 < t.x + t.w && t.y <= 500 && 500 < t.y + t.h);
        // An unchanged frame changes no tile.
        assert_eq!(g.update(&fb, &mut d).1, 0);
        g.invalidate();
        assert_eq!(g.update(&fb, &mut d).1, 60);
    }

    fn px(x0: usize, y0: usize, x1: usize, y1: usize) -> PxRect {
        PxRect { x0, y0, x1, y1 }
    }

    #[test]
    fn mark_px_marks_every_tile_touched() {
        // 10 × 6 tiles of 130 × 133 px; the last column is 110 px wide.
        let g = TileGrid::new(&geom(), 128);
        assert_eq!((g.nx, g.ny, g.tile_w, g.tile_h), (10, 6, 130, 133));
        let mut set = DirtySet::new(g.tiles.len());
        let mut marked = |r: PxRect| {
            g.mark_px(r, &mut set);
            set.take()
        };
        // The first pixel of tile (1, 2), and the last pixel of tile (0, 0).
        assert_eq!(marked(px(130, 266, 131, 267)), [21]);
        assert_eq!(marked(px(129, 132, 130, 133)), [0]);
        // Two pixels each way across a corner: four tiles.
        assert_eq!(marked(px(129, 132, 131, 134)), [0, 1, 10, 11]);
        // Sticking out of the canvas, outside it, and empty.
        assert_eq!(marked(px(1279, 797, 5000, 5000)), [59]);
        assert_eq!(marked(px(4000, 0, 5000, 10)), []);
        assert_eq!(marked(px(5, 5, 5, 9)), []);
    }

    #[test]
    fn regions_are_the_marked_tiles_as_rectangles() {
        let g = TileGrid::new(&geom(), 128);
        let mut set = DirtySet::new(g.tiles.len());
        // An L in the top left corner, and tile (5, 3) on its own.
        for i in [0, 1, 10, 35] {
            set.mark(i);
        }
        assert_eq!(
            g.regions(&mut set, 16),
            [
                px(0, 0, 260, 133),
                px(0, 133, 130, 266),
                px(650, 399, 780, 532)
            ]
        );
        assert_eq!(set.len(), 4, "few enough regions: the set is left alone");
        // Too many: one bounding box, and the set grows to it.
        assert_eq!(g.regions(&mut set, 2), [px(0, 0, 780, 532)]);
        assert_eq!(set.len(), 6 * 4);
        // Everything is one rectangle, whatever the size of the tiles at the edge.
        set.mark_all();
        assert_eq!(g.regions(&mut set, 16), [px(0, 0, 1280, 798)]);
        set.clear();
        assert_eq!(g.regions(&mut set, 16), []);
    }

    #[test]
    fn update_marked_hashes_the_marked_tiles_only() {
        let mut g = TileGrid::new(&geom(), 128);
        let mut fb = vec![30u8; 1280 * 798 * 4];
        let mut d = DirtySet::new(g.tiles.len());
        g.update(&fb, &mut d);
        d.take();
        // The first and the last tile change; only the last is looked at.
        fb[0] = 1;
        *fb.last_mut().unwrap() = 1;
        let mut which = DirtySet::new(g.tiles.len());
        which.mark(59);
        assert_eq!(g.update_marked(&which, &fb, &mut d, 1).1, 1);
        assert_eq!(d.take(), [59]);
        // The first tile's change is still there to be found.
        assert_eq!(g.update(&fb, &mut d).1, 1);
        assert_eq!(d.take(), [0]);
    }

    #[test]
    fn threads_hash_the_same_tiles_as_one() {
        let (mut one, mut four) = (TileGrid::new(&geom(), 128), TileGrid::new(&geom(), 128));
        let (mut d1, mut d4) = (DirtySet::new(60), DirtySet::new(60));
        // Not every tile, so that a chunk is not a plain range of tile indices.
        let mut which = DirtySet::new(60);
        (0..60).filter(|i| i % 9 != 1).for_each(|i| which.mark(i));
        assert!(which.len() >= crate::par::MIN_PARALLEL);
        let mut pass = |fb: &[u8]| {
            one.update_marked(&which, fb, &mut d1, 1);
            four.update_marked(&which, fb, &mut d4, 4);
            let hashes = |g: &TileGrid| g.tiles.iter().map(|t| t.hash).collect::<Vec<_>>();
            assert_eq!(hashes(&four), hashes(&one));
            let marked = d1.take();
            assert_eq!(d4.take(), marked);
            marked
        };
        let mut fb = vec![30u8; 1280 * 798 * 4];
        assert_eq!(pass(&fb).len(), 53);
        // One pixel in tiles 0, 10 (not looked at), 35 and 59.
        for (x, y) in [(5, 5), (5, 140), (700, 500), (1279, 797)] {
            fb[(y * 1280 + x) * 4] = 255;
        }
        assert_eq!(pass(&fb), [0, 35, 59]);
    }

    #[test]
    fn copy_tile_packs_rows() {
        let g = TileGrid::new(&Geometry::from_cells(4, 2, 2, 2, 1.0), 4);
        assert_eq!(g.tiles.len(), 2);
        let fb: Vec<u8> = (0..8 * 4 * 4).map(|i| i as u8).collect();
        let mut out = Vec::new();
        g.copy_tile(1, &fb, &mut out);
        assert_eq!(out.len(), 4 * 4 * 4);
        assert_eq!(&out[..16], &fb[16..32]);
        assert_eq!(&out[16..32], &fb[48..64]);
    }
}
