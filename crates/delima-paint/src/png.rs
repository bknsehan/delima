//! PNG import/export through safe GDK texture APIs.
//!
//! Import decodes a file through `gdk::Texture`/`TextureDownloader` into
//! straight RGBA8 pixels without writing the source. Export composites the
//! visible layer tree into a straight RGBA8 texture (preserving transparency)
//! and writes the PNG atomically.

use std::path::Path;

use gtk::gdk;
use gtk::gio;
use gtk::glib;
use gtk::prelude::*;

use crate::document::{Document, MAX_DIMENSION, MAX_PIXELS};
use crate::model::PaintError;
use crate::pixel::Rgba8;
use crate::renderer::composite_with_effects;
use crate::storage;
/// Explicit PNG export parameters: target dimensions and transparency.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExportOptions {
    pub width: u32,
    pub height: u32,
    pub transparent: bool,
}

impl ExportOptions {
    #[must_use]
    pub fn for_document(document: &Document) -> Self {
        Self {
            width: document.width(),
            height: document.height(),
            transparent: true,
        }
    }
}

fn validate_export_size(width: u32, height: u32) -> Result<(), PaintError> {
    if width == 0
        || height == 0
        || width > MAX_DIMENSION
        || height > MAX_DIMENSION
        || u64::from(width) * u64::from(height) > MAX_PIXELS
    {
        return Err(PaintError::Png(format!(
            "export dimensions {width}×{height} are outside the paint limits"
        )));
    }
    Ok(())
}

fn resize_pixels(pixels: &[Rgba8], width: u32, height: u32, new_w: u32, new_h: u32) -> Vec<Rgba8> {
    if width == new_w && height == new_h {
        return pixels.to_vec();
    }
    let mut out = vec![Rgba8::TRANSPARENT; (new_w as usize) * (new_h as usize)];
    let sx = width as f32 / new_w as f32;
    let sy = height as f32 / new_h as f32;
    for y in 0..new_h {
        for x in 0..new_w {
            let fx = (x as f32 + 0.5) * sx - 0.5;
            let fy = (y as f32 + 0.5) * sy - 0.5;
            let x0 = fx.floor() as i32;
            let y0 = fy.floor() as i32;
            let tx = fx - fx.floor();
            let ty = fy - fy.floor();
            let mut acc = [0.0f32; 4];
            for (oy, wy) in [(0, 1.0 - ty), (1, ty)] {
                let py = (y0 + oy).clamp(0, height as i32 - 1) as u32;
                for (ox, wx) in [(0, 1.0 - tx), (1, tx)] {
                    let px = (x0 + ox).clamp(0, width as i32 - 1) as u32;
                    let p = pixels[(py as usize) * (width as usize) + px as usize];
                    let weight = wx * wy;
                    let a = f32::from(p.a) / 255.0;
                    acc[0] += f32::from(p.r) * a * weight;
                    acc[1] += f32::from(p.g) * a * weight;
                    acc[2] += f32::from(p.b) * a * weight;
                    acc[3] += a * weight;
                }
            }
            if acc[3] > 1.0e-6 {
                let inv = 1.0 / acc[3];
                out[(y as usize) * (new_w as usize) + x as usize] = Rgba8::new(
                    (acc[0] * inv).round().clamp(0.0, 255.0) as u8,
                    (acc[1] * inv).round().clamp(0.0, 255.0) as u8,
                    (acc[2] * inv).round().clamp(0.0, 255.0) as u8,
                    (acc[3] * 255.0).round().clamp(0.0, 255.0) as u8,
                );
            }
        }
    }
    out
}

/// Straight RGBA8 pixels decoded from an image file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedPng {
    pub width: u32,
    pub height: u32,
    /// Row-major straight RGBA8 (`R, G, B, A`).
    pub rgba: Vec<u8>,
}

/// Decodes a PNG file into straight RGBA8 pixels.
pub fn decode_png(path: &Path) -> Result<DecodedPng, PaintError> {
    let texture = gdk::Texture::from_file(&gio::File::for_path(path))
        .map_err(|error| PaintError::Png(format!("Could not read image: {error}")))?;
    let width = u32::try_from(texture.width())
        .map_err(|_| PaintError::Png("image width is out of range".to_owned()))?;
    let height = u32::try_from(texture.height())
        .map_err(|_| PaintError::Png("image height is out of range".to_owned()))?;
    if width == 0
        || height == 0
        || width > MAX_DIMENSION
        || height > MAX_DIMENSION
        || u64::from(width) * u64::from(height) > MAX_PIXELS
    {
        return Err(PaintError::Png(format!(
            "image dimensions {width}×{height} exceed the paint canvas limit"
        )));
    }
    let mut downloader = gdk::TextureDownloader::new(&texture);
    downloader.set_format(gdk::MemoryFormat::R8g8b8a8);
    let (bytes, stride) = downloader.download_bytes();
    let width_usize = width as usize;
    let height_usize = height as usize;
    let row_bytes = width_usize
        .checked_mul(4)
        .ok_or_else(|| PaintError::Png("image size overflow".to_owned()))?;
    let source_len = stride
        .checked_mul(height_usize)
        .ok_or_else(|| PaintError::Png("image stride overflow".to_owned()))?;
    let data: &[u8] = bytes.as_ref();
    if stride < row_bytes || data.len() < source_len {
        return Err(PaintError::Png(
            "decoded image buffer is smaller than its dimensions".to_owned(),
        ));
    }
    let mut rgba = Vec::with_capacity(row_bytes * height_usize);
    for row in 0..height_usize {
        let start = row * stride;
        rgba.extend_from_slice(&data[start..start + row_bytes]);
    }
    Ok(DecodedPng {
        width,
        height,
        rgba,
    })
}

/// Encodes straight RGBA8 pixels as PNG bytes with alpha preserved.
pub fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, PaintError> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|count| count.checked_mul(4))
        .ok_or_else(|| PaintError::Png("image dimensions overflow".to_owned()))?;
    if rgba.len() != expected || width == 0 || height == 0 {
        return Err(PaintError::Png(
            "invalid RGBA buffer for PNG encoding".to_owned(),
        ));
    }
    let width_i32 = i32::try_from(width)
        .map_err(|_| PaintError::Png("image width is out of range".to_owned()))?;
    let height_i32 = i32::try_from(height)
        .map_err(|_| PaintError::Png("image height is out of range".to_owned()))?;
    let stride = width as usize * 4;
    let bytes = glib::Bytes::from_owned(rgba.to_vec());
    let texture = gdk::MemoryTexture::new(
        width_i32,
        height_i32,
        gdk::MemoryFormat::R8g8b8a8,
        &bytes,
        stride,
    );
    let png = texture.save_to_png_bytes();
    Ok(png.as_ref().to_vec())
}

/// Composites visible layers and effects and returns transparent PNG bytes.
pub fn encode_document_png(document: &Document) -> Result<Vec<u8>, PaintError> {
    encode_document_png_with_options(document, ExportOptions::for_document(document))
}

/// Composites with editable effects, resizes to explicit dimensions and
/// optionally flattens over white when transparency is disabled.
pub fn encode_document_png_with_options(
    document: &Document,
    options: ExportOptions,
) -> Result<Vec<u8>, PaintError> {
    validate_export_size(options.width, options.height)?;
    let effects = document.image_effects();
    let pixels = composite_with_effects(document, effects)?;
    let mut pixels = resize_pixels(
        &pixels,
        document.width(),
        document.height(),
        options.width,
        options.height,
    );
    if !options.transparent {
        let white = Rgba8::new(255, 255, 255, 255);
        for pixel in &mut pixels {
            *pixel = pixel.over(white);
        }
    }
    let mut rgba = Vec::with_capacity(pixels.len() * 4);
    for pixel in pixels {
        rgba.extend_from_slice(&[pixel.r, pixel.g, pixel.b, pixel.a]);
    }
    encode_rgba_png(options.width, options.height, &rgba)
}

/// Writes the composited document as a PNG atomically to `path`.
pub fn export_document_png(document: &Document, path: &Path) -> Result<(), PaintError> {
    let bytes = encode_document_png(document)?;
    storage::write_atomic(path, &bytes)?;
    Ok(())
}

/// Writes a PNG with explicit dimensions and transparency choice.
pub fn export_document_png_with_options(
    document: &Document,
    path: &Path,
    options: ExportOptions,
) -> Result<(), PaintError> {
    let bytes = encode_document_png_with_options(document, options)?;
    storage::write_atomic(path, &bytes)?;
    Ok(())
}
