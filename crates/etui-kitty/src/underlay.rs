//! Pixels drawn under egui: a native app's scene (e.g. a canvas) under its interface.

/// One pass's underlay. `KittyRenderer` copies it into the framebuffer and rasterises egui
/// over it.
pub struct UnderlayPixels<'a> {
    /// Destination rect in canvas pixels (clipped to the canvas by the renderer).
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    /// `w*h*4` bytes, tightly packed, OPAQUE premultiplied RGBA8, sRGB-encoded (egui's own
    /// convention; tiny-skia's `Pixmap` bytes as they are).
    pub rgba: &'a [u8],
    /// Opaque colour for canvas pixels outside the rect.
    pub outside: [u8; 4],
    /// Must change whenever `rgba`, the rect or `outside` change: an unchanged generation
    /// (with unchanged egui shapes) lets the renderer skip the raster and the hashing.
    pub generation: u64,
}

pub trait Underlay {
    /// Once per pass, after the UI ran and before egui is rasterised; `ppp` is the pass's
    /// pixels per point. `None` means no underlay this pass (the panel colour fills).
    fn pixels(&mut self, canvas_w: u32, canvas_h: u32, ppp: f32) -> Option<UnderlayPixels<'_>>;
}

/// Copies `u` into the `fw`×`fh` framebuffer `fb`, filling the rest with `u.outside`.
pub fn blit(fb: &mut [[u8; 4]], fw: usize, fh: usize, u: &UnderlayPixels) {
    let (x0, y0, uw) = (u.x as usize, u.y as usize, u.w as usize);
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
    if x0 == 0 && y0 == 0 && uw == fw && u.h as usize == fh {
        fb.as_flattened_mut().copy_from_slice(u.rgba);
        return;
    }
    let x1 = (x0 + uw).min(fw);
    let y1 = (y0 + u.h as usize).min(fh);
    for (y, row) in fb.chunks_exact_mut(fw).enumerate().take(fh) {
        if y < y0 || y >= y1 || x0 >= x1 {
            row.fill(u.outside);
            continue;
        }
        row[..x0].fill(u.outside);
        let src = &u.rgba[(y - y0) * uw * 4..][..(x1 - x0) * 4];
        row[x0..x1].as_flattened_mut().copy_from_slice(src);
        row[x1..].fill(u.outside);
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
}
