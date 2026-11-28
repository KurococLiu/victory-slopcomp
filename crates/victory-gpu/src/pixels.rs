//! (Neptune) Pixel maths with no OS calls: the overlay's canvas (premultiplied RGBA).
//!
//! Ported from the Neptune forks (neptunevi/main b900c6467 `pixels.rs`, GPL-3.0-or-later), cut to
//! what [`crate::overlay`] uses (their screenshot compositing, PNG filters and name shortening are
//! left out).

/// A premultiplied RGBA bitmap, top-down.
pub(crate) struct Bitmap {
    pub w: usize,
    pub h: usize,
    pub px: Vec<u8>,
}

impl Bitmap {
    pub fn new(w: usize, h: usize) -> Self {
        Bitmap { w, h, px: vec![0; w * h * 4] }
    }

    /// Lays `rgb` (straight colour) over pixel (x, y) with opacity `a` (0..=255).
    pub fn over(&mut self, x: usize, y: usize, rgb: [u8; 3], a: u32) {
        if x >= self.w || y >= self.h || a == 0 {
            return;
        }
        let p = &mut self.px[(y * self.w + x) * 4..][..4];
        let keep = 255 - a;
        for i in 0..3 {
            p[i] = ((u32::from(rgb[i]) * a + u32::from(p[i]) * keep + 127) / 255) as u8;
        }
        p[3] = (a + (u32::from(p[3]) * keep + 127) / 255) as u8;
    }

    /// A rounded rectangle with anti-aliased edges, `rgb` at opacity `a`.
    pub fn fill_round(&mut self, (x0, y0, w, h): (usize, usize, usize, usize), radius: f32, rgb: [u8; 3], a: u32) {
        for y in 0..h {
            for x in 0..w {
                let c = round_coverage(x as f32 + 0.5, y as f32 + 0.5, w as f32, h as f32, radius);
                self.over(x0 + x, y0 + y, rgb, (c * a as f32 + 0.5) as u32);
            }
        }
    }
}

/// Coverage (0..1) of pixel centre (x, y) by a `w` x `h` rectangle with corner radius `r`.
pub(crate) fn round_coverage(x: f32, y: f32, w: f32, h: f32, r: f32) -> f32 {
    let (qx, qy) = ((x - w / 2.0).abs() - (w / 2.0 - r), (y - h / 2.0).abs() - (h / 2.0 - r));
    let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    let d = outside + qx.max(qy).min(0.0) - r;
    (0.5 - d).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn over_premultiplies() {
        let mut bm = Bitmap::new(2, 1);
        bm.over(0, 0, [255, 255, 255], 255);
        bm.over(1, 0, [0, 0, 0], 128);
        assert_eq!(&bm.px[..4], [255, 255, 255, 255]);
        assert_eq!(&bm.px[4..], [0, 0, 0, 128]);
    }

    #[test]
    fn rounded_corners() {
        assert_eq!(round_coverage(50.0, 20.0, 100.0, 40.0, 8.0), 1.0);
        assert_eq!(round_coverage(0.5, 0.5, 100.0, 40.0, 8.0), 0.0);
        assert_eq!(round_coverage(50.0, 0.5, 100.0, 40.0, 8.0), 1.0);
    }
}
