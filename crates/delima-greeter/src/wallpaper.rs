//! Shared wallpaper decoding, CPU blur, and GTK picture crossfade helpers.
//!
//! The blurred variant is computed once from the decoded RGBA pixels with a
//! pure safe Rust separable box blur (three passes approximate a Gaussian) on
//! a downscaled cover-fit copy sized to the output. Both `delima-greeter` and
//! `delima-lock` reuse this so the sharp-to-blurred transition stays identical
//! without any GPU shader.

use std::path::Path;

use gtk::gdk;
use gtk::prelude::*;
use gtk::{ContentFit, Picture, Stack, StackTransitionType};

/// Number of separable box-blur passes; three approximate a Gaussian kernel.
const BLUR_PASSES: usize = 3;
/// Longest side of the blurred working buffer. Blurred wallpapers do not need
/// output resolution; stretching them with bilinear filtering stays smooth.
const BLUR_MAX_DIM: u32 = 640;
/// Crossfade duration between the sharp and blurred wallpaper layers.
pub const CROSSFADE_MS: u32 = 220;
/// Initial blurred reference size used before the surface reports its layout.
const DEFAULT_BLUR_SIZE: (u32, u32) = (1280, 800);

/// Top-down RGBA8 image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RgbaImage {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl RgbaImage {
    /// Creates an all-zero image (transparent black).
    #[must_use]
    pub fn new(width: u32, height: u32) -> Self {
        let len = width as usize * height as usize * 4;
        Self {
            width,
            height,
            pixels: vec![0; len],
        }
    }

    /// Decodes an image file through gdk-pixbuf into top-down RGBA8.
    #[must_use]
    pub fn from_path(path: &Path) -> Option<Self> {
        load_rgba(path)
    }

    /// Converts the pixel buffer into a `GdkMemoryTexture` for GTK widgets.
    #[must_use]
    pub fn into_texture(self) -> Option<gdk::Texture> {
        if self.width == 0 || self.height == 0 {
            return None;
        }
        let width = i32::try_from(self.width).ok()?;
        let height = i32::try_from(self.height).ok()?;
        let stride = self.width as usize * 4;
        let bytes = gtk::glib::Bytes::from_owned(self.pixels);
        let texture: gdk::Texture =
            gdk::MemoryTexture::new(width, height, gdk::MemoryFormat::R8g8b8a8, &bytes, stride)
                .upcast();
        Some(texture)
    }
}

/// Decodes an image file into top-down RGBA8, returning `None` on failure.
#[must_use]
pub fn load_rgba(path: &Path) -> Option<RgbaImage> {
    let pixbuf = gtk::gdk_pixbuf::Pixbuf::from_file(path).ok()?;
    let width = u32::try_from(pixbuf.width()).ok()?;
    let height = u32::try_from(pixbuf.height()).ok()?;
    if width == 0 || height == 0 {
        return None;
    }
    let channels = usize::try_from(pixbuf.n_channels()).ok()?;
    if channels != 3 && channels != 4 {
        return None;
    }
    let rowstride = usize::try_from(pixbuf.rowstride()).ok()?;
    let bytes = pixbuf.read_pixel_bytes();
    let source: &[u8] = bytes.as_ref();
    let mut pixels = vec![0u8; width as usize * height as usize * 4];
    for y in 0..height as usize {
        let src_row = y.checked_mul(rowstride)?;
        let dst_row = y.checked_mul(width as usize * 4)?;
        for x in 0..width as usize {
            let src = src_row.checked_add(x * channels)?;
            let dst = dst_row.checked_add(x * 4)?;
            if src + channels > source.len() || dst + 4 > pixels.len() {
                return None;
            }
            pixels[dst] = source[src];
            pixels[dst + 1] = source[src + 1];
            pixels[dst + 2] = source[src + 2];
            pixels[dst + 3] = if channels == 4 { source[src + 3] } else { 255 };
        }
    }
    Some(RgbaImage {
        width,
        height,
        pixels,
    })
}

/// Bilinear sample at pixel coordinates (clamped to the image bounds).
fn sample(source: &RgbaImage, x: f32, y: f32) -> [u8; 4] {
    if source.width == 0 || source.height == 0 {
        return [0; 4];
    }
    let max_x = source.width.saturating_sub(1) as f32;
    let max_y = source.height.saturating_sub(1) as f32;
    let x = x.clamp(0.0, max_x);
    let y = y.clamp(0.0, max_y);
    let x0 = x.floor() as u32;
    let y0 = y.floor() as u32;
    let x1 = (x0 + 1).min(source.width.saturating_sub(1));
    let y1 = (y0 + 1).min(source.height.saturating_sub(1));
    let tx = x - x0 as f32;
    let ty = y - y0 as f32;
    let at = |ix: u32, iy: u32, c: usize| -> f32 {
        source.pixels[(iy as usize * source.width as usize + ix as usize) * 4 + c] as f32
    };
    let mut out = [0u8; 4];
    for (c, value) in out.iter_mut().enumerate() {
        let top = at(x0, y0, c) * (1.0 - tx) + at(x1, y0, c) * tx;
        let bottom = at(x0, y1, c) * (1.0 - tx) + at(x1, y1, c) * tx;
        let mixed = top * (1.0 - ty) + bottom * ty;
        *value = mixed.round().clamp(0.0, 255.0) as u8;
    }
    out
}

/// Resamples `source` to fill `width x height` with cover cropping (centered).
#[must_use]
pub fn cover_resample(source: &RgbaImage, width: u32, height: u32) -> RgbaImage {
    let mut out = RgbaImage::new(width, height);
    if source.width == 0 || source.height == 0 || width == 0 || height == 0 {
        return out;
    }
    let sw = source.width as f32;
    let sh = source.height as f32;
    let scale = (width as f32 / sw).max(height as f32 / sh);
    let crop_w = width as f32 / scale;
    let crop_h = height as f32 / scale;
    let offset_x = (sw - crop_w) * 0.5;
    let offset_y = (sh - crop_h) * 0.5;
    for y in 0..height {
        let sy = offset_y + (y as f32 + 0.5) * crop_h / height as f32 - 0.5;
        let dst_row = y as usize * width as usize * 4;
        for x in 0..width {
            let sx = offset_x + (x as f32 + 0.5) * crop_w / width as f32 - 0.5;
            let pixel = sample(source, sx, sy);
            let dst = dst_row + x as usize * 4;
            out.pixels[dst..dst + 4].copy_from_slice(&pixel);
        }
    }
    out
}

/// Working dimensions of the blurred variant for an output size.
///
/// The aspect ratio matches the output so stretching the blurred result to
/// cover the output does not crop differently from the sharp wallpaper.
#[must_use]
pub fn blur_work_size(output_width: u32, output_height: u32) -> (u32, u32) {
    let width = output_width.max(1);
    let height = output_height.max(1);
    let longest = width.max(height);
    if longest <= BLUR_MAX_DIM {
        return (width, height);
    }
    let scale = BLUR_MAX_DIM as f64 / longest as f64;
    let scaled_w = ((width as f64 * scale).round() as u32).clamp(1, BLUR_MAX_DIM);
    let scaled_h = ((height as f64 * scale).round() as u32).clamp(1, BLUR_MAX_DIM);
    (scaled_w, scaled_h)
}

/// CPU-blurred variant of `source` sized for an `out_w x out_h` output.
#[must_use]
pub fn blurred_variant(source: &RgbaImage, out_w: u32, out_h: u32) -> RgbaImage {
    let (work_w, work_h) = blur_work_size(out_w, out_h);
    if source.width == 0 || source.height == 0 || work_w == 0 || work_h == 0 {
        return RgbaImage::new(work_w, work_h);
    }
    let mut image = cover_resample(source, work_w, work_h);
    let radius = ((work_w.min(work_h) as f32) / 34.0)
        .round()
        .clamp(3.0, 28.0) as usize;
    for _ in 0..BLUR_PASSES {
        box_blur_horizontal(&mut image, radius);
        box_blur_vertical(&mut image, radius);
    }
    image
}

fn box_blur_horizontal(image: &mut RgbaImage, radius: usize) {
    let width = image.width as usize;
    let height = image.height as usize;
    if width == 0 || height == 0 || radius == 0 {
        return;
    }
    let r = radius.min(width.saturating_sub(1));
    if r == 0 {
        return;
    }
    let window = (2 * r + 1) as i32;
    let mut out = vec![0u8; image.pixels.len()];
    for y in 0..height {
        let row = y * width * 4;
        let mut sums = [0i32; 4];
        for offset in -(r as isize)..=(r as isize) {
            let x = offset.clamp(0, width as isize - 1) as usize;
            for (c, sum) in sums.iter_mut().enumerate() {
                *sum += i32::from(image.pixels[row + x * 4 + c]);
            }
        }
        for x in 0..width {
            for (c, sum) in sums.iter().enumerate() {
                out[row + x * 4 + c] = (sum / window).clamp(0, 255) as u8;
            }
            let remove = (x as isize - r as isize).clamp(0, width as isize - 1) as usize;
            let add = (x as isize + r as isize + 1).clamp(0, width as isize - 1) as usize;
            for (c, sum) in sums.iter_mut().enumerate() {
                *sum += i32::from(image.pixels[row + add * 4 + c])
                    - i32::from(image.pixels[row + remove * 4 + c]);
            }
        }
    }
    image.pixels = out;
}

fn box_blur_vertical(image: &mut RgbaImage, radius: usize) {
    let width = image.width as usize;
    let height = image.height as usize;
    if width == 0 || height == 0 || radius == 0 {
        return;
    }
    let r = radius.min(height.saturating_sub(1));
    if r == 0 {
        return;
    }
    let window = (2 * r + 1) as i32;
    let mut out = vec![0u8; image.pixels.len()];
    for x in 0..width {
        let column = x * 4;
        let mut sums = [0i32; 4];
        for offset in -(r as isize)..=(r as isize) {
            let y = offset.clamp(0, height as isize - 1) as usize;
            let index = y * width * 4 + column;
            for (c, sum) in sums.iter_mut().enumerate() {
                *sum += i32::from(image.pixels[index + c]);
            }
        }
        for y in 0..height {
            let index = y * width * 4 + column;
            for (c, sum) in sums.iter().enumerate() {
                out[index + c] = (sum / window).clamp(0, 255) as u8;
            }
            let remove = (y as isize - r as isize).clamp(0, height as isize - 1) as usize;
            let add = (y as isize + r as isize + 1).clamp(0, height as isize - 1) as usize;
            let remove_index = remove * width * 4 + column;
            let add_index = add * width * 4 + column;
            for (c, sum) in sums.iter_mut().enumerate() {
                *sum += i32::from(image.pixels[add_index + c])
                    - i32::from(image.pixels[remove_index + c]);
            }
        }
    }
    image.pixels = out;
}

/// Built-in Tupai-like gradient backdrop used when no wallpaper is configured.
///
/// The generated image is small and opaque; the lock renderer stretches it
/// with cover scaling, and its blurred variant feeds the crossfade.
#[must_use]
pub fn gradient_image(width: u32, height: u32, dark: bool, accent: (u8, u8, u8)) -> RgbaImage {
    let width = width.max(1);
    let height = height.max(1);
    let mut image = RgbaImage::new(width, height);
    let (base_a, base_b, base_c) = if dark {
        ([16.0, 18.0, 24.0], [25.0, 26.0, 34.0], [17.0, 19.0, 26.0])
    } else {
        (
            [238.0, 241.0, 247.0],
            [228.0, 232.0, 241.0],
            [244.0, 246.0, 250.0],
        )
    };
    let accent = [
        f64::from(accent.0),
        f64::from(accent.1),
        f64::from(accent.2),
    ];
    let accent_alpha = if dark { 0.28 } else { 0.20 };
    for y in 0..height {
        let v = (y as f64 + 0.5) / height as f64;
        for x in 0..width {
            let u = (x as f64 + 0.5) / width as f64;
            // Diagonal interpolation across the three stops.
            let t = (u * 0.35 + v * 0.65).clamp(0.0, 1.0);
            let (from, to, blend) = if t < 0.52 {
                (base_a, base_b, t / 0.52)
            } else {
                (base_b, base_c, (t - 0.52) / 0.48)
            };
            let mut rgb = [0.0f64; 3];
            for c in 0..3 {
                rgb[c] = from[c] + (to[c] - from[c]) * blend;
            }
            for (cx, cy, alpha) in [
                (0.20, 0.18, accent_alpha),
                (0.82, 0.84, accent_alpha * 0.64),
            ] {
                let dx = (u - cx) * 1.35;
                let dy = (v - cy) * 1.0;
                let dist = (dx * dx + dy * dy).sqrt();
                let falloff = (1.0 - dist / 0.55).clamp(0.0, 1.0);
                let weight = falloff * falloff * alpha;
                for c in 0..3 {
                    rgb[c] = rgb[c] * (1.0 - weight) + accent[c] * weight;
                }
            }
            let dst = (y as usize * width as usize + x as usize) * 4;
            image.pixels[dst] = rgb[0].round().clamp(0.0, 255.0) as u8;
            image.pixels[dst + 1] = rgb[1].round().clamp(0.0, 255.0) as u8;
            image.pixels[dst + 2] = rgb[2].round().clamp(0.0, 255.0) as u8;
            image.pixels[dst + 3] = 255;
        }
    }
    image
}

/// Builds the two-page GTK wallpaper stack (sharp below, blurred above) used
/// by both the greeter backdrop and the lock preview window.
///
/// Returns the stack, the blurred picture handle (for layout-driven recompute)
/// and the sharp page. When no wallpaper decoded, both pages are empty boxes
/// and the CSS gradient on the backdrop remains visible.
#[must_use]
pub fn build_stacked_pictures(
    source: Option<&RgbaImage>,
    animates: bool,
) -> (Stack, Option<Picture>, Option<Picture>) {
    let stack = Stack::new();
    stack.set_hexpand(true);
    stack.set_vexpand(true);
    stack.set_hhomogeneous(true);
    stack.set_vhomogeneous(true);
    stack.set_can_target(false);
    apply_wallpaper_transition(&stack, animates);

    let sharp_picture = source.and_then(|image| {
        let picture = Picture::new();
        picture.set_content_fit(ContentFit::Cover);
        picture.set_can_shrink(true);
        picture.set_hexpand(true);
        picture.set_vexpand(true);
        let texture = image.clone().into_texture()?;
        picture.set_paintable(Some(&texture));
        Some(picture)
    });
    let blurred_picture = source.and_then(|image| {
        let picture = Picture::new();
        picture.set_content_fit(ContentFit::Cover);
        picture.set_can_shrink(true);
        picture.set_hexpand(true);
        picture.set_vexpand(true);
        let blurred = blurred_variant(image, DEFAULT_BLUR_SIZE.0, DEFAULT_BLUR_SIZE.1);
        let texture = blurred.into_texture()?;
        picture.set_paintable(Some(&texture));
        Some(picture)
    });

    let sharp_page: gtk::Widget = match &sharp_picture {
        Some(picture) => picture.clone().upcast(),
        None => gtk::Box::new(gtk::Orientation::Vertical, 0).upcast(),
    };
    let blurred_page: gtk::Widget = match &blurred_picture {
        Some(picture) => picture.clone().upcast(),
        None => gtk::Box::new(gtk::Orientation::Vertical, 0).upcast(),
    };
    stack.add_named(&sharp_page, Some("sharp"));
    stack.add_named(&blurred_page, Some("blurred"));
    stack.set_visible_child_name("sharp");
    (stack, blurred_picture, sharp_picture)
}

/// Applies the crossfade or instant transition to a wallpaper stack.
pub fn apply_wallpaper_transition(stack: &Stack, enabled: bool) {
    stack.set_transition_type(if enabled {
        StackTransitionType::Crossfade
    } else {
        StackTransitionType::None
    });
    stack.set_transition_duration(if enabled { CROSSFADE_MS } else { 0 });
}

/// Recomputes and installs the blurred picture for an output size.
pub fn update_blurred_picture(
    picture: &Picture,
    source: &RgbaImage,
    output_width: u32,
    output_height: u32,
) {
    let blurred = blurred_variant(source, output_width, output_height);
    if let Some(texture) = blurred.into_texture() {
        picture.set_paintable(Some(&texture));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(width: u32, height: u32, pixel: [u8; 4]) -> RgbaImage {
        let mut image = RgbaImage::new(width, height);
        for chunk in image.pixels.chunks_exact_mut(4) {
            chunk.copy_from_slice(&pixel);
        }
        image
    }

    #[test]
    fn blur_work_size_caps_longest_side_and_keeps_aspect() {
        assert_eq!(blur_work_size(1920, 1080), (640, 360));
        assert_eq!(blur_work_size(800, 1280), (400, 640));
        assert_eq!(blur_work_size(320, 200), (320, 200));
        assert_eq!(blur_work_size(0, 0), (1, 1));
    }

    #[test]
    fn uniform_image_survives_blur_unchanged() {
        let image = solid(64, 48, [40, 80, 120, 255]);
        let blurred = blurred_variant(&image, 640, 480);
        assert!(
            blurred
                .pixels
                .chunks_exact(4)
                .all(|pixel| pixel == [40, 80, 120, 255])
        );
    }

    #[test]
    fn blur_smooths_a_single_bright_pixel() {
        let mut image = solid(32, 32, [0, 0, 0, 255]);
        let center = (16 * 32 + 16) * 4;
        image.pixels[center..center + 4].copy_from_slice(&[255, 255, 255, 255]);
        let sharp = cover_resample(&image, 32, 32);
        let blurred = blurred_variant(&image, 32, 32);
        let center_after = blurred.pixels[(16 * 32 + 16) * 4];
        let neighbor_after = blurred.pixels[(16 * 32 + 18) * 4];
        assert!(center_after < 255, "impulse must spread: {center_after}");
        assert!(
            neighbor_after > 0,
            "neighbor must receive blur: {neighbor_after}"
        );
        assert_eq!(sharp.pixels[(16 * 32 + 16) * 4], 255);
    }

    #[test]
    fn cover_resample_crops_centered_without_distortion() {
        let mut image = solid(4, 2, [0, 0, 0, 255]);
        // Paint the middle two columns white; a 2x2 cover crop should keep white.
        for y in 0..2 {
            for x in 1..3 {
                let index = (y * 4 + x) * 4;
                image.pixels[index..index + 4].copy_from_slice(&[255, 255, 255, 255]);
            }
        }
        let resized = cover_resample(&image, 2, 2);
        assert_eq!(resized.width, 2);
        assert_eq!(resized.height, 2);
        assert!(resized.pixels.chunks_exact(4).all(|p| p[0] > 240));
    }

    #[test]
    fn gradient_has_expected_dimensions_and_opaque_alpha() {
        let image = gradient_image(64, 40, true, (225, 29, 72));
        assert_eq!(image.pixels.len(), 64 * 40 * 4);
        assert!(image.pixels.chunks_exact(4).all(|pixel| pixel[3] == 255));
    }

    #[test]
    fn gdk_pixbuf_decodes_png_without_gtk_initialization() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let path = std::env::temp_dir().join(format!(
            "delima-wallpaper-decode-{}-{unique}.png",
            std::process::id()
        ));
        let pixbuf = gtk::gdk_pixbuf::Pixbuf::new(gtk::gdk_pixbuf::Colorspace::Rgb, true, 8, 8, 4)
            .expect("pixbuf");
        pixbuf.savev(&path, "png", &[]).expect("save png");
        let decoded = load_rgba(&path).expect("decode png");
        assert_eq!((decoded.width, decoded.height), (8, 4));
        assert_eq!(decoded.pixels.len(), 8 * 4 * 4);
        // The blurred variant must also work on a decoded buffer.
        let blurred = blurred_variant(&decoded, 1280, 800);
        assert!(blurred.width <= BLUR_MAX_DIM && blurred.height <= BLUR_MAX_DIM);
        let _ = std::fs::remove_file(&path);
    }
}

/// Shared desktop and settings renderer. Decode at most the output resolution,
/// but preserve source coordinates for unscaled center and tile placement.
pub fn backdrop(path: &Path, mode: &str, screen: (i32, i32), preview: bool) -> gtk::DrawingArea {
    use gtk::gdk::gdk_pixbuf::Pixbuf;
    let area = gtk::DrawingArea::new();
    area.set_hexpand(true);
    area.set_vexpand(true);
    let (sw, sh) = (screen.0.max(1), screen.1.max(1));
    let bound = if preview {
        (720, 480)
    } else {
        (sw.min(4096), sh.min(4096))
    };
    let dims = Pixbuf::file_info(path).map(|(_, w, h)| (w.max(1), h.max(1)));
    let image = Pixbuf::from_file_at_scale(path, bound.0, bound.1, true).ok();
    let mode = mode.to_owned();
    area.set_draw_func(move |_, cr, w, h| {
        cr.set_source_rgb(0.06, 0.06, 0.08);
        let _ = cr.paint();
        let (Some(image), Some((iw, ih))) = (&image, dims) else {
            return;
        };
        let (w, h) = (w as f64, h as f64);
        let (iw, ih) = (iw as f64, ih as f64);
        let (sx, sy) = (w / iw, h / ih);
        let (dw, dh) = match mode.as_str() {
            "Stretch" => (w, h),
            "Center" | "Tile" => (iw * w / sw as f64, ih * h / sh as f64),
            _ => {
                let s = if mode == "Fit" {
                    sx.min(sy)
                } else {
                    sx.max(sy)
                };
                (iw * s, ih * s)
            }
        };
        if mode != "Tile" {
            cr.translate((w - dw) / 2., (h - dh) / 2.);
        }
        cr.scale(dw / image.width() as f64, dh / image.height() as f64);
        cr.set_source_pixbuf(image, 0., 0.);
        if mode == "Tile" {
            cr.source().set_extend(gtk::cairo::Extend::Repeat);
        }
        let _ = cr.paint();
    });
    area
}
