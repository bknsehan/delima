//! Pixel representation and compositing math.
//!
//! Pixels are **straight (non-premultiplied) RGBA8, sRGB-encoded**, in
//! `R, G, B, A` byte order with alpha in `0..=255` (`0` transparent, `255`
//! opaque). Fully transparent pixels are canonical `(0, 0, 0, 0)`.
//!
//! All compositing uses integer arithmetic with round-half-up (`+ d/2`)
//! division so results are deterministic across platforms.

/// One straight RGBA8 pixel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Rgba8 {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba8 {
    /// Canonical transparent pixel.
    pub const TRANSPARENT: Self = Self::new(0, 0, 0, 0);

    #[must_use]
    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    #[must_use]
    pub const fn is_transparent(self) -> bool {
        self.a == 0
    }

    /// Porter-Duff source-over: `self` is the source, drawn over `dst`.
    ///
    /// With `sa = src.a`, `da = dst.a`:
    ///
    /// ```text
    /// den   = sa * 255 + da * (255 - sa)
    /// out.a = round(den / 255)
    /// out.c = round((src.c * sa * 255 + dst.c * da * (255 - sa)) / den)
    /// ```
    #[must_use]
    pub fn over(self, dst: Self) -> Self {
        let sa = u32::from(self.a);
        if sa == 0 {
            return dst;
        }
        if sa == 255 {
            return Self::new(self.r, self.g, self.b, 255);
        }
        let da = u32::from(dst.a);
        let inv = 255 - sa;
        let dst_factor = da * inv;
        let den = sa * 255 + dst_factor;
        let out_a = (den + 127) / 255;
        if out_a == 0 {
            return Self::TRANSPARENT;
        }
        let channel = |s: u8, d: u8| -> u8 {
            let num = u32::from(s) * sa * 255 + u32::from(d) * dst_factor;
            ((num + den / 2) / den) as u8
        };
        Self {
            r: channel(self.r, dst.r),
            g: channel(self.g, dst.g),
            b: channel(self.b, dst.b),
            a: out_a as u8,
        }
    }

    /// Destination-out erase: removes `coverage` alpha from `self`.
    ///
    /// RGB is preserved for partial erasure and cleared to zero when the
    /// resulting alpha reaches zero.
    #[must_use]
    pub fn erased_by(self, coverage: u8) -> Self {
        if coverage == 0 {
            return self;
        }
        if self.a == 0 {
            return Self::TRANSPARENT;
        }
        let remaining = 255 - u32::from(coverage);
        let out_a = (u32::from(self.a) * remaining + 127) / 255;
        if out_a == 0 {
            Self::TRANSPARENT
        } else {
            Self::new(self.r, self.g, self.b, out_a as u8)
        }
    }
}

/// Scale an 8-bit alpha or opacity value by `factor` (`0..=255`), rounding
/// half up.
#[must_use]
pub(crate) fn scale_u8(value: u8, factor: u8) -> u8 {
    ((u16::from(value) * u16::from(factor) + 127) / 255) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn over_identity_and_opaque() {
        let red = Rgba8::new(255, 0, 0, 255);
        let blue = Rgba8::new(0, 0, 255, 255);
        assert_eq!(Rgba8::TRANSPARENT.over(blue), blue);
        assert_eq!(red.over(blue), red);
        assert_eq!(Rgba8::new(1, 2, 3, 0).over(blue), blue);
    }

    #[test]
    fn over_half_black_on_white() {
        let src = Rgba8::new(0, 0, 0, 128);
        let dst = Rgba8::new(255, 255, 255, 255);
        let out = src.over(dst);
        assert_eq!(out.a, 255);
        // round(255 * 255 * (255 - 128) / (128*255 + 255*127))
        assert_eq!(out.r, 127);
        assert_eq!(out.g, 127);
        assert_eq!(out.b, 127);
    }

    #[test]
    fn erase_removes_alpha_and_canonicalizes() {
        let pixel = Rgba8::new(10, 20, 30, 255);
        let half = pixel.erased_by(128);
        assert_eq!(half.a, 127);
        assert_eq!((half.r, half.g, half.b), (10, 20, 30));
        assert_eq!(pixel.erased_by(255), Rgba8::TRANSPARENT);
        assert_eq!(Rgba8::TRANSPARENT.erased_by(200), Rgba8::TRANSPARENT);
    }
}
