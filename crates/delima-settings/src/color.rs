//! Dominant vibrant color extraction from a wallpaper's pixels.
//!
//! Pure Rust and display-free: callers hand over decoded RGBA8 bytes (the
//! settings app downloads them from a `gdk::Texture`) and get back the accent
//! color that reads best as a UI tint.

use tupai::AccentColor;

/// Hue buckets used to group colorful pixels.
const HUE_BUCKETS: usize = 36;
/// Below this saturation a pixel counts as muddy gray, not a color.
const MIN_SATURATION: f64 = 0.22;
/// Pixels darker than this contribute nothing usable as an accent.
const MIN_VALUE: f64 = 0.12;
/// Pixels brighter than this are usually glare, not identity.
const MAX_VALUE: f64 = 0.98;

/// Picks the accent that best represents a wallpaper.
///
/// Pixels are bucketed by hue and weighted by saturation and value, so a
/// handful of vivid pixels beat a large muddy-gray area. Near-black and
/// near-white pixels are ignored; a completely desaturated image yields `None`
/// rather than an arbitrary gray accent.
#[must_use]
pub fn dominant_vibrant_color(width: u32, height: u32, rgba: &[u8]) -> Option<AccentColor> {
    let (width, height) = (width as usize, height as usize);
    if width == 0 || height == 0 || rgba.len() < width * height * 4 {
        return None;
    }

    // Hue-bucket sums: weight, and the weight-scaled RGB sums so the final
    // color is the average of the winning bucket, not its bucket center.
    let mut weights = [0.0_f64; HUE_BUCKETS];
    let mut sums = [[0.0_f64; 3]; HUE_BUCKETS];

    for pixel in rgba.as_chunks::<4>().0 {
        let [r, g, b, a] = *pixel;
        if a < 128 {
            continue;
        }
        let (hue, saturation, value) = to_hsv(r, g, b);
        if saturation < MIN_SATURATION || !(MIN_VALUE..=MAX_VALUE).contains(&value) {
            continue;
        }
        // Favor saturated, mid-bright pixels: those are the ones a user reads
        // as "the color of this wallpaper".
        let weight = saturation * saturation * (1.0 - (value - 0.55).abs());
        if weight <= 0.0 {
            continue;
        }
        let bucket = ((hue / 360.0) * HUE_BUCKETS as f64) as usize % HUE_BUCKETS;
        weights[bucket] += weight;
        sums[bucket][0] += f64::from(r) * weight;
        sums[bucket][1] += f64::from(g) * weight;
        sums[bucket][2] += f64::from(b) * weight;
    }

    let (bucket, weight) = weights
        .iter()
        .copied()
        .enumerate()
        .max_by(|left, right| left.1.total_cmp(&right.1))?;
    if weight <= 0.0 {
        return None;
    }

    let channel = |index: usize| (sums[bucket][index] / weight).round().clamp(0.0, 255.0) as u8;
    Some(AccentColor::from_rgb(channel(0), channel(1), channel(2)))
}

/// HSV with hue in degrees and saturation/value in `0.0..=1.0`.
fn to_hsv(r: u8, g: u8, b: u8) -> (f64, f64, f64) {
    let (r, g, b) = (
        f64::from(r) / 255.0,
        f64::from(g) / 255.0,
        f64::from(b) / 255.0,
    );
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let delta = max - min;
    if delta <= f64::EPSILON {
        return (0.0, 0.0, max);
    }
    let hue = if max == r {
        60.0 * (((g - b) / delta) % 6.0)
    } else if max == g {
        60.0 * ((b - r) / delta + 2.0)
    } else {
        60.0 * ((r - g) / delta + 4.0)
    };
    (if hue < 0.0 { hue + 360.0 } else { hue }, delta / max, max)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(pixels: &[(u8, u8, u8, u8)]) -> Vec<u8> {
        pixels
            .iter()
            .flat_map(|pixel| [pixel.0, pixel.1, pixel.2, pixel.3])
            .collect()
    }

    #[test]
    fn empty_or_truncated_input_yields_none() {
        assert_eq!(dominant_vibrant_color(0, 0, &[]), None);
        assert_eq!(dominant_vibrant_color(2, 2, &[0, 0, 0, 255]), None);
    }

    #[test]
    fn gray_wallpaper_has_no_accent() {
        let mut pixels = Vec::new();
        for value in [30_u8, 90, 140, 200, 250] {
            pixels.extend(std::iter::repeat_n((value, value, value, 255), 16));
        }
        let bytes = image(&pixels);
        assert_eq!(dominant_vibrant_color(16, 5, &bytes), None);
    }

    #[test]
    fn a_small_vivid_patch_beats_a_large_muddy_area() {
        // 400 muddy brown-gray pixels vs 40 vivid teal pixels.
        let mut pixels = vec![(112, 106, 100, 255); 400];
        pixels.extend(std::iter::repeat_n((0, 200, 200, 255), 40));
        let bytes = image(&pixels);
        let accent = dominant_vibrant_color(440, 1, &bytes).expect("teal accent");
        assert!(accent.g > 150 && accent.b > 150, "got {}", accent.to_hex());
        assert!(accent.r < 100, "got {}", accent.to_hex());
    }

    #[test]
    fn fully_transparent_pixels_are_ignored() {
        let mut pixels = vec![(255, 0, 0, 0); 100];
        pixels.push((20, 40, 220, 255));
        let bytes = image(&pixels);
        let accent = dominant_vibrant_color(101, 1, &bytes).expect("blue accent");
        assert_eq!(accent, AccentColor::from_rgb(20, 40, 220));
    }

    #[test]
    fn returns_the_average_of_the_winning_hue_bucket() {
        let bytes = image(&[(200, 20, 20, 255), (220, 40, 40, 255)]);
        let accent = dominant_vibrant_color(2, 1, &bytes).expect("red accent");
        // A weighted average of the two reds, not one of the source pixels.
        assert!((200..=220).contains(&accent.r), "got {}", accent.to_hex());
        assert!((20..=40).contains(&accent.g), "got {}", accent.to_hex());
        assert_eq!(accent.g, accent.b);
    }
}
