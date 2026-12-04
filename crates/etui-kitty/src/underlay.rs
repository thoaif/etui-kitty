//! Pixels drawn under egui, such as a native app's scene under its interface.

use crate::damage::PxRect;

/// One pass's underlay. `KittyRenderer` copies it into the framebuffer and rasterises egui
/// over it.
pub struct UnderlayPixels<'a> {
    /// The destination rect in canvas pixels. The renderer clips it to the canvas.
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    /// `w*h*4` bytes with no padding between rows, as premultiplied RGBA8, sRGB-encoded.
    /// Every pixel must be opaque. This is egui's own convention, and tiny-skia's `Pixmap`
    /// bytes can be passed as they are.
    pub rgba: &'a [u8],
    /// Opaque colour for canvas pixels outside the rect.
    pub outside: [u8; 4],
    /// Must change whenever `rgba`, the rect or `outside` change. With an unchanged
    /// generation and unchanged egui shapes, the renderer skips the raster and the hashing.
    pub generation: u64,
}

pub trait Underlay {
    /// Called once per pass, after the UI ran and before egui is rasterised. `ppp` is the
    /// pass's pixels per point. `None` means no underlay this pass, and the panel colour
    /// fills the canvas.
    fn pixels(&mut self, canvas_w: u32, canvas_h: u32, ppp: f32) -> Option<UnderlayPixels<'_>>;
}

/// Copies `u` into the `fw`×`fh` framebuffer `fb`, filling the rest with `u.outside`.
pub fn blit(fb: &mut [[u8; 4]], fw: usize, fh: usize, u: &UnderlayPixels) {
    let all = PxRect {
        x0: 0,
        y0: 0,
        x1: fw,
        y1: fh,
    };
    blit_rect(fb, fw, u, all);
}

/// Like `blit`, for the pixels in `r` only (`r` must lie inside the framebuffer).
pub fn blit_rect(fb: &mut [[u8; 4]], fw: usize, u: &UnderlayPixels, r: PxRect) {
    let (ux0, uy0, uw) = (u.x as usize, u.y as usize, u.w as usize);
    assert_eq!(u.rgba.len(), uw * u.h as usize * 4, "underlay size");
    debug_assert!(
        u.rgba
            .as_chunks::<4>()
            .0
            .iter()
            .step_by(997)
            .all(|p| p[3] == 255),
        "underlay must be opaque"
    );
    // The part of each row of `r` that the underlay covers.
    let x0 = ux0.clamp(r.x0, r.x1);
    let x1 = (ux0 + uw).clamp(x0, r.x1);
    let uy1 = uy0 + u.h as usize;
    for y in r.y0..r.y1 {
        let row = &mut fb[y * fw + r.x0..y * fw + r.x1];
        if y < uy0 || y >= uy1 || x0 >= x1 {
            row.fill(u.outside);
            continue;
        }
        row[..x0 - r.x0].fill(u.outside);
        let src = &u.rgba[((y - uy0) * uw + (x0 - ux0)) * 4..][..(x1 - x0) * 4];
        row[x0 - r.x0..x1 - r.x0]
            .as_flattened_mut()
            .copy_from_slice(src);
        row[x1 - r.x0..].fill(u.outside);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn underlay_subrect_fills_outside() {
        let (fw, fh) = (6, 4);
        let mut fb = vec![[0u8; 4]; fw * fh];
        let rgba: Vec<u8> = (0..3 * 2).flat_map(|i| [i as u8, 0, 0, 255]).collect();
        let u = UnderlayPixels {
            x: 2,
            y: 1,
            w: 3,
            h: 2,
            rgba: &rgba,
            outside: [9, 9, 9, 255],
            generation: 1,
        };
        blit(&mut fb, fw, fh, &u);
        let o = [9, 9, 9, 255];
        assert_eq!(&fb[..6], &[o; 6]);
        assert_eq!(
            &fb[6..12],
            &[o, o, [0, 0, 0, 255], [1, 0, 0, 255], [2, 0, 0, 255], o]
        );
        assert_eq!(
            &fb[12..18],
            &[o, o, [3, 0, 0, 255], [4, 0, 0, 255], [5, 0, 0, 255], o]
        );
        assert_eq!(&fb[18..], &[o; 6]);
        // A rect sticking out of the canvas is clipped.
        let u = UnderlayPixels { x: 4, ..u };
        blit(&mut fb, fw, fh, &u);
        assert_eq!(&fb[6..12], &[o, o, o, o, [0, 0, 0, 255], [1, 0, 0, 255]]);
        // The whole canvas: one copy.
        let full: Vec<u8> = (0..fw * fh).flat_map(|_| [7, 7, 7, 255]).collect();
        let u = UnderlayPixels {
            x: 0,
            y: 0,
            w: fw as u32,
            h: fh as u32,
            rgba: &full,
            outside: o,
            generation: 2,
        };
        blit(&mut fb, fw, fh, &u);
        assert!(fb.iter().all(|p| *p == [7, 7, 7, 255]));
    }

    #[test]
    fn blit_rect_matches_blit_inside_and_leaves_the_rest() {
        let (fw, fh) = (7, 6);
        let rgba: Vec<u8> = (0..4 * 3).flat_map(|i| [i as u8 + 1, 0, 0, 255]).collect();
        let u = UnderlayPixels {
            x: 2,
            y: 2,
            w: 4,
            h: 3,
            rgba: &rgba,
            outside: [9, 9, 9, 255],
            generation: 1,
        };
        let mut want = vec![[0u8; 4]; fw * fh];
        blit(&mut want, fw, fh, &u);
        let marker = [200, 200, 200, 255];
        for x0 in 0..fw {
            for x1 in x0 + 1..=fw {
                let r = PxRect {
                    x0,
                    y0: 1,
                    x1,
                    y1: 5,
                };
                let mut fb = vec![marker; fw * fh];
                blit_rect(&mut fb, fw, &u, r);
                for y in 0..fh {
                    for x in 0..fw {
                        let inside = (r.x0..r.x1).contains(&x) && (r.y0..r.y1).contains(&y);
                        let want = if inside { want[y * fw + x] } else { marker };
                        assert_eq!(fb[y * fw + x], want, "({x},{y}) of {r:?}");
                    }
                }
            }
        }
    }
}
