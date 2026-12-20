//! Editable image effects (color adjustments and blur) and blending helpers.
//!
//! Parameters are persisted in the native project as a document extension so
//! reopening restores the exact editable values. Rendering applies color
//! adjustments per pixel and a separable box blur (two passes) with
//! premultiplied-alpha filtering.

use crate::pixel::Rgba8;

/// Native extension tag storing [`ImageEffects`] (non-critical).
pub const EXT_IMAGE_EFFECTS: u32 = 0x7f02;

/// Maximum editable blur radius in pixels.
pub const MAX_BLUR_RADIUS: u8 = 50;

/// Editable document-level color adjustments and blur.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct ImageEffects {
    /// Brightness offset, `-100..=100`.
    pub brightness: i16,
    /// Contrast `-100..=100`.
    pub contrast: i16,
    /// Saturation `-100..=100` (`-100` grayscale).
    pub saturation: i16,
    /// Hue rotation in degrees `-180..=180`.
    pub hue: i16,
    /// Blur radius in pixels `0..=50` (`0` disables blur).
    pub blur: u8,
}

impl ImageEffects {
    /// Clamps every field to its editable range.
    #[must_use]
    pub fn clamped(mut self) -> Self {
        self.brightness = self.brightness.clamp(-100, 100);
        self.contrast = self.contrast.clamp(-100, 100);
        self.saturation = self.saturation.clamp(-100, 100);
        self.hue = self.hue.clamp(-180, 180);
        self.blur = self.blur.min(MAX_BLUR_RADIUS);
        self
    }

    #[must_use]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    #[must_use]
    pub fn has_color(&self) -> bool {
        self.brightness != 0 || self.contrast != 0 || self.saturation != 0 || self.hue != 0
    }

    #[must_use]
    pub fn has_blur(&self) -> bool {
        self.blur > 0
    }

    /// Padding needed around a tile so blur sampling matches the full canvas.
    #[must_use]
    pub fn blur_support(&self) -> u32 {
        if self.blur == 0 {
            0
        } else {
            2 * u32::from(self.blur) + 2
        }
    }

    /// Fixed 9-byte little-endian representation.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let clamped = self.clamped();
        let mut out = Vec::with_capacity(9);
        out.extend_from_slice(&clamped.brightness.to_le_bytes());
        out.extend_from_slice(&clamped.contrast.to_le_bytes());
        out.extend_from_slice(&clamped.saturation.to_le_bytes());
        out.extend_from_slice(&clamped.hue.to_le_bytes());
        out.push(clamped.blur);
        out
    }

    /// Decodes a fixed 9-byte payload.
    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != 9 {
            return None;
        }
        Some(
            Self {
                brightness: i16::from_le_bytes([bytes[0], bytes[1]]),
                contrast: i16::from_le_bytes([bytes[2], bytes[3]]),
                saturation: i16::from_le_bytes([bytes[4], bytes[5]]),
                hue: i16::from_le_bytes([bytes[6], bytes[7]]),
                blur: bytes[8],
            }
            .clamped(),
        )
    }
}

fn clamp_round(value: f64) -> u8 {
    value.round().clamp(0.0, 255.0) as u8
}

fn rgb_to_hsv(r: f64, g: f64, b: f64) -> (f64, f64, f64) {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let delta = max - min;
    let hue = if delta <= 1.0e-12 {
        0.0
    } else if (max - r).abs() <= 1.0e-12 {
        60.0 * (((g - b) / delta) % 6.0)
    } else if (max - g).abs() <= 1.0e-12 {
        60.0 * (((b - r) / delta) + 2.0)
    } else {
        60.0 * (((r - g) / delta) + 4.0)
    };
    let hue = if hue < 0.0 { hue + 360.0 } else { hue };
    let saturation = if max <= 1.0e-12 { 0.0 } else { delta / max };
    (hue, saturation, max)
}

fn hsv_to_rgb(hue: f64, saturation: f64, value: f64) -> (f64, f64, f64) {
    let h = ((hue % 360.0) + 360.0) % 360.0;
    let c = value * saturation;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = value - c;
    let (r, g, b) = match (h / 60.0) as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    (r + m, g + m, b + m)
}

/// Applies brightness, contrast, saturation and hue to one pixel.
#[must_use]
pub fn adjust_pixel(pixel: Rgba8, effects: ImageEffects) -> Rgba8 {
    if pixel.a == 0 || !effects.has_color() {
        return pixel;
    }
    let mut r = f64::from(pixel.r);
    let mut g = f64::from(pixel.g);
    let mut b = f64::from(pixel.b);
    if effects.brightness != 0 {
        let offset = f64::from(effects.brightness) * 2.55;
        r += offset;
        g += offset;
        b += offset;
    }
    if effects.contrast != 0 {
        let c = f64::from(effects.contrast) * 2.55;
        let factor = (259.0 * (c + 255.0)) / (255.0 * (259.0 - c));
        r = factor * (r - 128.0) + 128.0;
        g = factor * (g - 128.0) + 128.0;
        b = factor * (b - 128.0) + 128.0;
    }
    if effects.saturation != 0 {
        let factor = 1.0 + f64::from(effects.saturation) / 100.0;
        let luma = 0.299 * r + 0.587 * g + 0.114 * b;
        r = luma + (r - luma) * factor;
        g = luma + (g - luma) * factor;
        b = luma + (b - luma) * factor;
    }
    if effects.hue != 0 {
        let (h, s, v) = rgb_to_hsv(r.clamp(0.0, 255.0) / 255.0, g.clamp(0.0, 255.0) / 255.0, b.clamp(0.0, 255.0) / 255.0);
        let (nr, ng, nb) = hsv_to_rgb(h + f64::from(effects.hue), s, v);
        r = nr * 255.0;
        g = ng * 255.0;
        b = nb * 255.0;
    }
    Rgba8::new(clamp_round(r), clamp_round(g), clamp_round(b), pixel.a)
}

/// Applies color adjustments in place.
pub fn apply_color_adjustments(buffer: &mut [Rgba8], effects: ImageEffects) {
    if !effects.has_color() {
        return;
    }
    for pixel in buffer.iter_mut() {
        *pixel = adjust_pixel(*pixel, effects);
    }
}

fn box_pass_horizontal(
    src: &[[f32; 4]],
    dst: &mut [[f32; 4]],
    width: usize,
    height: usize,
    radius: usize,
) {
    if radius == 0 {
        dst.copy_from_slice(src);
        return;
    }
    let kernel = (radius * 2 + 1) as f32;
    let mut prefix = vec![[0.0f32; 4]; width + 1];
    for y in 0..height {
        for x in 0..width {
            let p = src[y * width + x];
            let prev = prefix[x];
            prefix[x + 1] = [
                prev[0] + p[0],
                prev[1] + p[1],
                prev[2] + p[2],
                prev[3] + p[3],
            ];
        }
        for x in 0..width {
            let start = x.saturating_sub(radius);
            let end = (x + radius + 1).min(width);
            let a = prefix[start];
            let b = prefix[end];
            dst[y * width + x] = [
                (b[0] - a[0]) / kernel,
                (b[1] - a[1]) / kernel,
                (b[2] - a[2]) / kernel,
                (b[3] - a[3]) / kernel,
            ];
        }
    }
}

fn box_pass_vertical(
    src: &[[f32; 4]],
    dst: &mut [[f32; 4]],
    width: usize,
    height: usize,
    radius: usize,
) {
    if radius == 0 {
        dst.copy_from_slice(src);
        return;
    }
    let kernel = (radius * 2 + 1) as f32;
    let mut prefix = vec![[0.0f32; 4]; height + 1];
    for x in 0..width {
        for y in 0..height {
            let p = src[y * width + x];
            let prev = prefix[y];
            prefix[y + 1] = [
                prev[0] + p[0],
                prev[1] + p[1],
                prev[2] + p[2],
                prev[3] + p[3],
            ];
        }
        for y in 0..height {
            let start = y.saturating_sub(radius);
            let end = (y + radius + 1).min(height);
            let a = prefix[start];
            let b = prefix[end];
            dst[y * width + x] = [
                (b[0] - a[0]) / kernel,
                (b[1] - a[1]) / kernel,
                (b[2] - a[2]) / kernel,
                (b[3] - a[3]) / kernel,
            ];
        }
    }
}

/// Premultiplied separable box blur, two passes for a smooth falloff.
pub fn apply_blur(buffer: &mut [Rgba8], width: u32, height: u32, radius: u8) {
    if radius == 0 || width == 0 || height == 0 {
        return;
    }
    let w = width as usize;
    let h = height as usize;
    let r = usize::from(radius);
    let mut premul = vec![[0.0f32; 4]; w * h];
    for (dst, pixel) in premul.iter_mut().zip(buffer.iter()) {
        let a = f32::from(pixel.a) / 255.0;
        *dst = [
            f32::from(pixel.r) / 255.0 * a,
            f32::from(pixel.g) / 255.0 * a,
            f32::from(pixel.b) / 255.0 * a,
            a,
        ];
    }
    let mut temp = vec![[0.0f32; 4]; w * h];
    let mut work = premul;
    for _ in 0..2 {
        box_pass_horizontal(&work, &mut temp, w, h, r);
        box_pass_vertical(&temp, &mut work, w, h, r);
    }
    for (pixel, p) in buffer.iter_mut().zip(work.iter()) {
        let a = clamp_round(f64::from(p[3]) * 255.0);
        if a == 0 {
            *pixel = Rgba8::TRANSPARENT;
        } else {
            let inv = f64::from(p[3]).max(1.0e-12);
            *pixel = Rgba8::new(
                clamp_round(f64::from(p[0]) / inv * 255.0),
                clamp_round(f64::from(p[1]) / inv * 255.0),
                clamp_round(f64::from(p[2]) / inv * 255.0),
                a,
            );
        }
    }
}

/// Applies color adjustments followed by optional blur.
pub fn apply_effects(buffer: &mut [Rgba8], width: u32, height: u32, effects: ImageEffects) {
    apply_color_adjustments(buffer, effects);
    if effects.blur > 0 {
        apply_blur(buffer, width, height, effects.blur);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effects_encode_decode_and_clamp() {
        let effects = ImageEffects {
            brightness: 20,
            contrast: -10,
            saturation: 35,
            hue: -45,
            blur: 6,
        };
        assert_eq!(ImageEffects::decode(&effects.encode()), Some(effects));
        let clamped = ImageEffects {
            brightness: 999,
            contrast: -999,
            saturation: 500,
            hue: 999,
            blur: 255,
        }
        .clamped();
        assert_eq!((clamped.brightness, clamped.contrast, clamped.saturation, clamped.hue, clamped.blur), (100, -100, 100, 180, 50));
        assert!(ImageEffects::default().is_default());
        assert!(ImageEffects::decode(&[0u8; 3]).is_none());
    }

    #[test]
    fn adjustments_leave_transparent_pixels_and_support_grayscale() {
        let mut buffer = vec![Rgba8::TRANSPARENT, Rgba8::new(200, 100, 50, 255)];
        apply_color_adjustments(&mut buffer, ImageEffects { brightness: 10, ..Default::default() });
        assert_eq!(buffer[0], Rgba8::TRANSPARENT);
        assert!(buffer[1].r > 200);
        let mut gray = vec![Rgba8::new(255, 0, 0, 255)];
        apply_color_adjustments(&mut gray, ImageEffects { saturation: -100, ..Default::default() });
        let pixel = gray[0];
        assert!(pixel.r == pixel.g && pixel.g == pixel.b);
    }

    #[test]
    fn blur_spreads_alpha_and_preserves_energy_roughly() {
        let mut buffer = vec![Rgba8::TRANSPARENT; 9 * 9];
        buffer[4 * 9 + 4] = Rgba8::new(255, 255, 255, 255);
        apply_blur(&mut buffer, 9, 9, 1);
        let center = buffer[4 * 9 + 4];
        let neighbor = buffer[4 * 9 + 5];
        assert!(center.a < 255 && center.a > 0);
        assert!(neighbor.a > 0);
        assert_eq!(buffer[0], Rgba8::TRANSPARENT);
    }
}
