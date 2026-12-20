//! Pixbuf conversion, orientation, saving and clipboard helpers.

use std::path::Path;
use std::time::{Duration, SystemTime};

use delima_viewer::Transform;
use gtk::cairo;
use gtk::gdk;
use gtk::gdk_pixbuf::prelude::*;
use gtk::gdk_pixbuf::{Pixbuf, PixbufAnimation, PixbufAnimationIter, PixbufRotation};
use gtk::glib;
use gtk::prelude::*;

fn pixbuf_rgba(pixbuf: &Pixbuf) -> Option<(i32, i32, Vec<u8>)> {
    let width = pixbuf.width();
    let height = pixbuf.height();
    if width <= 0 || height <= 0 {
        return None;
    }
    let width_usize = usize::try_from(width).ok()?;
    let height_usize = usize::try_from(height).ok()?;
    let channels = usize::try_from(pixbuf.n_channels()).ok()?;
    if channels != 3 && channels != 4 {
        return None;
    }
    let rowstride = usize::try_from(pixbuf.rowstride()).ok()?;
    let row_bytes = width_usize.checked_mul(channels)?;
    let source_len = rowstride.checked_mul(height_usize)?;
    if rowstride < row_bytes {
        return None;
    }
    let bytes = pixbuf.read_pixel_bytes();
    let data: &[u8] = bytes.as_ref();
    if data.len() < source_len {
        return None;
    }
    let mut rgba = vec![0u8; width_usize.checked_mul(height_usize)?.checked_mul(4)?];
    let mut dest_offset = 0;
    for row in 0..height_usize {
        let source_start = row * rowstride;
        let source_row = &data[source_start..source_start + row_bytes];
        for pixel in source_row.chunks_exact(channels) {
            rgba[dest_offset] = pixel[0];
            rgba[dest_offset + 1] = pixel[1];
            rgba[dest_offset + 2] = pixel[2];
            rgba[dest_offset + 3] = if channels == 4 { pixel[3] } else { 255 };
            dest_offset += 4;
        }
    }
    Some((width, height, rgba))
}

/// Converts a decoded pixbuf to a premultiplied ARGB32 Cairo surface.
pub fn pixbuf_to_surface(pixbuf: &Pixbuf) -> Option<cairo::ImageSurface> {
    let (width, height, rgba) = pixbuf_rgba(pixbuf)?;
    let width_usize = usize::try_from(width).ok()?;
    let height_usize = usize::try_from(height).ok()?;
    let stride = width_usize.checked_mul(4)?;
    let mut pixels = vec![0u8; stride.checked_mul(height_usize)?];
    for (source, dest) in rgba.chunks_exact(4).zip(pixels.chunks_exact_mut(4)) {
        let alpha = u32::from(source[3]);
        dest[0] = ((u32::from(source[2]) * alpha + 127) / 255) as u8;
        dest[1] = ((u32::from(source[1]) * alpha + 127) / 255) as u8;
        dest[2] = ((u32::from(source[0]) * alpha + 127) / 255) as u8;
        dest[3] = source[3];
    }
    let stride = i32::try_from(stride).ok()?;
    cairo::ImageSurface::create_for_data(pixels, cairo::Format::ARgb32, width, height, stride).ok()
}

/// Applies the non-destructive orientation state to a source pixbuf.
pub fn orient_pixbuf(source: &Pixbuf, transform: Transform) -> Option<Pixbuf> {
    let mut current = if transform.flipped() {
        source.flip(true)?
    } else {
        source.clone()
    };
    let angle = match transform.rotation() % 4 {
        0 => return Some(current),
        1 => PixbufRotation::Clockwise,
        2 => PixbufRotation::Upsidedown,
        3 => PixbufRotation::Counterclockwise,
        _ => return Some(current),
    };
    current = current.rotate_simple(angle)?;
    Some(current)
}

/// Default delay when an animation frame does not report a usable delay.
pub const FALLBACK_FRAME_DELAY: Duration = Duration::from_millis(100);

/// A decoded image, either a single pixbuf or a multi-frame animation.
pub enum ImageSource {
    Static(Pixbuf),
    Animated(PixbufAnimation),
}

/// Loads `path`, detecting animations with gdk-pixbuf's animation loader.
#[allow(deprecated)]
pub fn load_source(path: &Path) -> Result<ImageSource, String> {
    match PixbufAnimation::from_file(path) {
        Ok(animation) if !animation.is_static_image() => Ok(ImageSource::Animated(animation)),
        Ok(animation) => match animation.static_image() {
            Some(pixbuf) => Ok(ImageSource::Static(pixbuf)),
            None => Pixbuf::from_file(path)
                .map(ImageSource::Static)
                .map_err(|error| error.to_string()),
        },
        Err(_) => Pixbuf::from_file(path)
            .map(ImageSource::Static)
            .map_err(|error| error.to_string()),
    }
}

/// Starts an animation at the current time and returns its first frame.
pub fn animation_first_frame(animation: &PixbufAnimation) -> (Pixbuf, PixbufAnimationIter) {
    let iter = animation.iter(None);
    let pixbuf = iter.pixbuf();
    (pixbuf, iter)
}

/// Advances `iter` to the current time and returns the active frame.
pub fn advance_animation(iter: &PixbufAnimationIter) -> Pixbuf {
    let _ = iter.advance(SystemTime::now());
    iter.pixbuf()
}

/// Frame delay honored from the animation iterator, with a safe fallback.
#[must_use]
pub fn frame_delay(delay: Option<Duration>) -> Duration {
    match delay {
        Some(delay) if !delay.is_zero() => delay,
        _ => FALLBACK_FRAME_DELAY,
    }
}

/// Decodes a small, aspect-preserving thumbnail for the filmstrip.
pub fn load_thumbnail(path: &Path, width: i32, height: i32) -> Option<Pixbuf> {
    Pixbuf::from_file_at_scale(path, width, height, true).ok()
}

/// Converts a decoded pixbuf to a GDK memory texture for widget display.
pub fn pixbuf_to_memory_texture(pixbuf: &Pixbuf) -> Option<gdk::MemoryTexture> {
    let (width, height, rgba) = pixbuf_rgba(pixbuf)?;
    let stride = usize::try_from(width).ok()?.checked_mul(4)?;
    let bytes = glib::Bytes::from_owned(rgba);
    Some(gdk::MemoryTexture::new(
        width,
        height,
        gdk::MemoryFormat::R8g8b8a8,
        &bytes,
        stride,
    ))
}

/// Saves `pixbuf` to `path` using the gdk-pixbuf saver named `format`.
pub fn save_pixbuf(pixbuf: &Pixbuf, path: &Path, format: &str) -> Result<(), String> {
    let options: &[(&str, &str)] = if format == "jpeg" {
        &[("quality", "92")]
    } else {
        &[]
    };
    let bytes = pixbuf
        .save_to_bufferv(format, options)
        .map_err(|error| error.to_string())?;
    std::fs::write(path, bytes).map_err(|error| error.to_string())
}

/// Places the oriented pixbuf on the default clipboard as a texture.
pub fn copy_to_clipboard(pixbuf: &Pixbuf) -> bool {
    let Some(display) = gdk::Display::default() else {
        return false;
    };
    let Some((width, height, rgba)) = pixbuf_rgba(pixbuf) else {
        return false;
    };
    let Some(stride) = usize::try_from(width).ok().and_then(|w| w.checked_mul(4)) else {
        return false;
    };
    let bytes = glib::Bytes::from_owned(rgba);
    let texture =
        gdk::MemoryTexture::new(width, height, gdk::MemoryFormat::R8g8b8a8, &bytes, stride);
    display.clipboard().set_texture(&texture);
    true
}
