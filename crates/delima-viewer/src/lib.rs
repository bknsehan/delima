//! Pure model, sibling scanner, image transforms and zoom math for
//! `delima-viewer`.
//!
//! This crate deliberately stays free of GTK so every rule here is testable
//! without a display: the UI layer in `src/ui/` builds on these types.

#![forbid(unsafe_code)]

use std::cmp::Ordering;
use std::ffi::OsStr;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

/// The application ID shared by the binary, windows and desktop integration.
pub const APP_ID: &str = "io.delima.DelimaViewer";
/// The product name shown in the title bar and taskbar.
pub const APP_NAME: &str = "Image Viewer";
/// The custom application icon name shipped under `delima-icons`.
pub const ICON_NAME: &str = "delima-viewer";

/// Image extensions the viewer opens and scans for among siblings.
pub const IMAGE_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "webp", "gif", "bmp", "tif", "tiff", "svg", "ico",
];

/// Whether `path` has a recognised image extension (case-insensitive).
#[must_use]
pub fn is_image_path(path: &Path) -> bool {
    path.extension().and_then(OsStr::to_str).is_some_and(|ext| {
        let ext = ext.to_ascii_lowercase();
        IMAGE_EXTENSIONS.contains(&ext.as_str())
    })
}

fn strip_leading_zeros(digits: &[u8]) -> &[u8] {
    let mut index = 0;
    while index + 1 < digits.len() && digits[index] == b'0' {
        index += 1;
    }
    &digits[index..]
}

/// Natural, case-insensitive filename ordering: digit runs compare numerically.
#[must_use]
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let a_lower = a.to_lowercase();
    let b_lower = b.to_lowercase();
    let a_bytes = a_lower.as_bytes();
    let b_bytes = b_lower.as_bytes();
    let (mut i, mut j) = (0usize, 0usize);
    while i < a_bytes.len() && j < b_bytes.len() {
        if a_bytes[i].is_ascii_digit() && b_bytes[j].is_ascii_digit() {
            let a_start = i;
            while i < a_bytes.len() && a_bytes[i].is_ascii_digit() {
                i += 1;
            }
            let b_start = j;
            while j < b_bytes.len() && b_bytes[j].is_ascii_digit() {
                j += 1;
            }
            let a_num = strip_leading_zeros(&a_bytes[a_start..i]);
            let b_num = strip_leading_zeros(&b_bytes[b_start..j]);
            let order = a_num.len().cmp(&b_num.len()).then_with(|| a_num.cmp(b_num));
            if order != Ordering::Equal {
                return order;
            }
        } else {
            if a_bytes[i] != b_bytes[j] {
                return a_bytes[i].cmp(&b_bytes[j]);
            }
            i += 1;
            j += 1;
        }
    }
    let remaining = (a_bytes.len() - i).cmp(&(b_bytes.len() - j));
    if remaining != Ordering::Equal {
        return remaining;
    }
    a.cmp(b)
}

fn file_name_key(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Scans `dir` for regular image files, sorted naturally by filename.
///
/// Unreadable directories yield an empty list; non-image files and
/// subdirectories (even ones named like images) are skipped.
#[must_use]
pub fn scan_images(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return files;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if is_image_path(&path) && path.is_file() {
            files.push(path);
        }
    }
    files.sort_by(|a, b| natural_cmp(&file_name_key(a), &file_name_key(b)));
    files
}

/// The ordered set of images around the currently opened file.
#[derive(Clone, Debug, Default)]
pub struct Library {
    files: Vec<PathBuf>,
    index: usize,
}

impl Library {
    /// Opens `path`: a file is selected among its naturally sorted sibling
    /// images (and inserted if its extension is not recognised), while a
    /// directory opens its first image.
    #[must_use]
    pub fn open(path: &Path) -> Self {
        if path.is_dir() {
            return Self {
                files: scan_images(path),
                index: 0,
            };
        }
        let dir = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let mut files = scan_images(dir);
        let target_name = path.file_name();
        let found = target_name.and_then(|name| {
            files
                .iter()
                .position(|candidate| candidate.file_name() == Some(name))
        });
        let index = match found {
            Some(index) => index,
            None => {
                let target_key = file_name_key(path);
                let position = files
                    .iter()
                    .position(|candidate| {
                        natural_cmp(&file_name_key(candidate), &target_key) == Ordering::Greater
                    })
                    .unwrap_or(files.len());
                files.insert(position, path.to_path_buf());
                position
            }
        };
        Self { files, index }
    }

    /// The ordered image paths.
    #[must_use]
    pub fn files(&self) -> &[PathBuf] {
        &self.files
    }

    /// The selected index.
    #[must_use]
    pub fn index(&self) -> usize {
        self.index
    }

    /// Number of images in the library.
    #[must_use]
    pub fn len(&self) -> usize {
        self.files.len()
    }

    /// Whether the library holds no images.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// The currently selected image.
    #[must_use]
    pub fn current(&self) -> Option<&Path> {
        self.files.get(self.index).map(PathBuf::as_path)
    }

    /// Selects `index` when it is in range.
    pub fn select(&mut self, index: usize) -> bool {
        if index < self.files.len() {
            self.index = index;
            true
        } else {
            false
        }
    }

    /// Moves `delta` positions with wrap-around. Returns whether the selection
    /// changed (a one-image library never changes).
    pub fn step(&mut self, delta: i32) -> bool {
        if self.files.is_empty() {
            return false;
        }
        let len = self.files.len() as i32;
        let next = (self.index as i32 + delta).rem_euclid(len) as usize;
        let changed = next != self.index;
        self.index = next;
        changed
    }

    /// Removes the current image and advances to the next image, falling back
    /// to the previous one when the last image was removed.
    pub fn remove_current(&mut self) -> Option<PathBuf> {
        if self.files.is_empty() || self.index >= self.files.len() {
            return None;
        }
        let removed = self.files.remove(self.index);
        if self.files.is_empty() {
            self.index = 0;
        } else if self.index >= self.files.len() {
            self.index = self.files.len() - 1;
        }
        Some(removed)
    }
}

/// Non-destructive orientation state: the display is the horizontal flip of
/// the source (when `flipped`) followed by `rotation` clockwise quarter turns.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Transform {
    rotation: u8,
    flipped: bool,
}

impl Transform {
    /// Clockwise quarter turns applied after the optional horizontal flip.
    #[must_use]
    pub fn rotation(self) -> u8 {
        self.rotation % 4
    }

    /// Whether the source is horizontally flipped before rotation.
    #[must_use]
    pub fn flipped(self) -> bool {
        self.flipped
    }

    /// Rotates the displayed image 90° clockwise.
    #[must_use]
    pub fn rotate_right(self) -> Self {
        Self {
            rotation: (self.rotation + 1) % 4,
            flipped: self.flipped,
        }
    }

    /// Rotates the displayed image 90° counter-clockwise.
    #[must_use]
    pub fn rotate_left(self) -> Self {
        Self {
            rotation: (self.rotation + 3) % 4,
            flipped: self.flipped,
        }
    }

    /// Mirrors the displayed image left-to-right.
    #[must_use]
    pub fn flip_horizontal(self) -> Self {
        Self {
            rotation: (4 - self.rotation) % 4,
            flipped: !self.flipped,
        }
    }

    /// Mirrors the displayed image top-to-bottom.
    #[must_use]
    pub fn flip_vertical(self) -> Self {
        Self {
            rotation: (6 - self.rotation) % 4,
            flipped: !self.flipped,
        }
    }

    /// Whether the displayed dimensions have width and height swapped.
    #[must_use]
    pub fn swaps_axes(self) -> bool {
        self.rotation % 2 == 1
    }

    /// The displayed dimensions for a source of `size`.
    #[must_use]
    pub fn output_size(self, size: (u32, u32)) -> (u32, u32) {
        if self.swaps_axes() {
            (size.1, size.0)
        } else {
            size
        }
    }

    /// Maps a source pixel coordinate to its displayed coordinate.
    #[must_use]
    pub fn map_point(self, point: (u32, u32), size: (u32, u32)) -> (u32, u32) {
        let (width, height) = size;
        let (mut x, y) = point;
        if self.flipped {
            x = width.saturating_sub(1).saturating_sub(x);
        }
        match self.rotation % 4 {
            0 => (x, y),
            1 => (height.saturating_sub(1).saturating_sub(y), x),
            2 => (
                width.saturating_sub(1).saturating_sub(x),
                height.saturating_sub(1).saturating_sub(y),
            ),
            3 => (y, width.saturating_sub(1).saturating_sub(x)),
            _ => unreachable!(),
        }
    }
}

/// Smallest allowed zoom factor.
pub const MIN_ZOOM: f64 = 0.05;
/// Largest allowed zoom factor.
pub const MAX_ZOOM: f64 = 16.0;
/// Multiplicative step for keyboard/button zoom.
pub const ZOOM_FACTOR: f64 = 1.25;

/// Clamps a zoom factor into the supported range.
///
/// Non-finite or non-positive inputs fall back to 1:1.
#[must_use]
pub fn clamp_scale(scale: f64) -> f64 {
    if scale.is_nan() || scale <= 0.0 {
        1.0
    } else {
        scale.clamp(MIN_ZOOM, MAX_ZOOM)
    }
}

/// Scale that fits an image of `image_size` inside `viewport_size`.
#[must_use]
pub fn fit_scale(viewport_w: f64, viewport_h: f64, image_w: f64, image_h: f64) -> f64 {
    if viewport_w <= 0.0 || viewport_h <= 0.0 || image_w <= 0.0 || image_h <= 0.0 {
        return 1.0;
    }
    clamp_scale((viewport_w / image_w).min(viewport_h / image_h))
}

/// Next zoom level one step in.
#[must_use]
pub fn step_zoom_in(scale: f64) -> f64 {
    clamp_scale(clamp_scale(scale) * ZOOM_FACTOR)
}

/// Next zoom level one step out.
#[must_use]
pub fn step_zoom_out(scale: f64) -> f64 {
    clamp_scale(clamp_scale(scale) / ZOOM_FACTOR)
}

/// Maps a zoom factor onto the logarithmic `0..=100` slider range.
#[must_use]
pub fn zoom_to_slider(scale: f64) -> f64 {
    let scale = clamp_scale(scale);
    let ratio = (scale / MIN_ZOOM).ln() / (MAX_ZOOM / MIN_ZOOM).ln();
    (ratio * 100.0).clamp(0.0, 100.0)
}

/// Maps a logarithmic slider value in `0..=100` onto a zoom factor.
#[must_use]
pub fn slider_to_zoom(value: f64) -> f64 {
    let value = if value.is_finite() {
        value.clamp(0.0, 100.0)
    } else {
        0.0
    };
    if value <= 0.0 {
        return MIN_ZOOM;
    }
    if value >= 100.0 {
        return MAX_ZOOM;
    }
    let ln_min = MIN_ZOOM.ln();
    let ln_max = MAX_ZOOM.ln();
    clamp_scale((ln_min + (value / 100.0) * (ln_max - ln_min)).exp())
}

/// Applies a Ctrl+scroll wheel delta to a zoom factor.
///
/// Negative deltas (wheel up) zoom in; positive deltas zoom out.
#[must_use]
pub fn apply_scroll_zoom(scale: f64, delta_y: f64) -> f64 {
    let delta = if delta_y.is_finite() {
        delta_y.clamp(-8.0, 8.0)
    } else {
        0.0
    };
    clamp_scale(clamp_scale(scale) * 1.1_f64.powf(-delta))
}

/// Clamps a pan offset so the scaled image cannot be dragged away from the
/// viewport; images smaller than the viewport stay centered.
#[must_use]
pub fn clamp_pan(
    pan: (f64, f64),
    scaled_size: (f64, f64),
    viewport_size: (f64, f64),
) -> (f64, f64) {
    if viewport_size.0 <= 0.0 || viewport_size.1 <= 0.0 {
        return (0.0, 0.0);
    }
    let max_x = ((scaled_size.0 - viewport_size.0) / 2.0).max(0.0);
    let max_y = ((scaled_size.1 - viewport_size.1) / 2.0).max(0.0);
    let x = if pan.0.is_finite() {
        pan.0.clamp(-max_x, max_x)
    } else {
        0.0
    };
    let y = if pan.1.is_finite() {
        pan.1.clamp(-max_y, max_y)
    } else {
        0.0
    };
    (x, y)
}

/// Top-left position and size of the scaled image inside the viewport.
#[must_use]
pub fn centered_rect(
    viewport_size: (f64, f64),
    scaled_size: (f64, f64),
    pan: (f64, f64),
) -> (f64, f64, f64, f64) {
    let (pan_x, pan_y) = clamp_pan(pan, scaled_size, viewport_size);
    let x = (viewport_size.0 - scaled_size.0) / 2.0 + pan_x;
    let y = (viewport_size.1 - scaled_size.1) / 2.0 + pan_y;
    (x, y, scaled_size.0, scaled_size.1)
}

/// Human-readable file size for the status strip.
#[must_use]
pub fn format_file_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let size = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if size < MIB {
        format!("{:.1} KiB", size / KIB)
    } else if size < GIB {
        format!("{:.1} MiB", size / MIB)
    } else {
        format!("{:.1} GiB", size / GIB)
    }
}

/// The gdk-pixbuf saver format for a raster extension, if writable.
#[must_use]
pub fn save_format_for_path(path: &Path) -> Option<&'static str> {
    let ext = path
        .extension()
        .and_then(OsStr::to_str)?
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("png"),
        "jpg" | "jpeg" => Some("jpeg"),
        "webp" => Some("webp"),
        "gif" => Some("gif"),
        "bmp" => Some("bmp"),
        "tif" | "tiff" => Some("tiff"),
        "ico" => Some("ico"),
        _ => None,
    }
}

/// Resolves a Save Copy target: known raster extensions keep their path and
/// format, anything else is saved as PNG with a `.png` extension.
#[must_use]
pub fn resolve_save_target(path: &Path) -> (PathBuf, &'static str) {
    match save_format_for_path(path) {
        Some(format) => (path.to_path_buf(), format),
        None => (path.with_extension("png"), "png"),
    }
}

/// Default slideshow interval in milliseconds.
pub const SLIDESHOW_INTERVAL_MS: u64 = 3_500;

/// Pixel count in megapixels (1 MP = 1,000,000 pixels).
#[must_use]
pub fn megapixels(width: u32, height: u32) -> f64 {
    (f64::from(width) * f64::from(height)) / 1_000_000.0
}

/// Human-readable megapixel count for the properties drawer.
#[must_use]
pub fn format_megapixels(width: u32, height: u32) -> String {
    let mp = megapixels(width, height);
    if mp >= 1.0 {
        format!("{mp:.1} MP")
    } else {
        format!("{mp:.2} MP")
    }
}

fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let remainder = a % b;
        a = b;
        b = remainder;
    }
    a
}

/// Exact reduced aspect ratio (`None` when either dimension is zero).
#[must_use]
pub fn simplified_aspect_ratio(width: u32, height: u32) -> Option<(u32, u32)> {
    if width == 0 || height == 0 {
        return None;
    }
    let divisor = gcd(width, height);
    Some((width / divisor, height / divisor))
}

/// Reduced aspect ratio label such as `16:9`.
#[must_use]
pub fn format_aspect_ratio(width: u32, height: u32) -> String {
    match simplified_aspect_ratio(width, height) {
        Some((width, height)) => format!("{width}:{height}"),
        None => "—".to_string(),
    }
}

/// Display name of the image format derived from the file extension.
#[must_use]
pub fn image_format_label(path: &Path) -> String {
    let Some(extension) = path.extension().and_then(OsStr::to_str) else {
        return "Unknown".to_string();
    };
    match extension.to_ascii_lowercase().as_str() {
        "png" => "PNG".to_string(),
        "jpg" | "jpeg" => "JPEG".to_string(),
        "webp" => "WebP".to_string(),
        "gif" => "GIF".to_string(),
        "bmp" => "BMP".to_string(),
        "tif" | "tiff" => "TIFF".to_string(),
        "svg" => "SVG".to_string(),
        "ico" => "ICO".to_string(),
        other if !other.is_empty() => other.to_ascii_uppercase(),
        _ => "Unknown".to_string(),
    }
}

/// Parsed metadata from a JPEG APP1 Exif segment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExifData {
    pub make: Option<String>,
    pub model: Option<String>,
    pub date_time_original: Option<String>,
    pub orientation: Option<u16>,
    pub exposure_time: Option<String>,
    pub f_number: Option<String>,
    pub iso: Option<u32>,
}

impl ExifData {
    /// Whether any supported EXIF field was found.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.make.is_none()
            && self.model.is_none()
            && self.date_time_original.is_none()
            && self.orientation.is_none()
            && self.exposure_time.is_none()
            && self.f_number.is_none()
            && self.iso.is_none()
    }
}

/// Human-readable EXIF orientation name, when the value is standard.
#[must_use]
pub fn orientation_label(orientation: u16) -> Option<&'static str> {
    match orientation {
        1 => Some("Normal"),
        2 => Some("Mirror horizontal"),
        3 => Some("Rotate 180°"),
        4 => Some("Mirror vertical"),
        5 => Some("Mirror horizontal and rotate 270° CW"),
        6 => Some("Rotate 90° CW"),
        7 => Some("Mirror horizontal and rotate 90° CW"),
        8 => Some("Rotate 270° CW"),
        _ => None,
    }
}

/// Parses basic EXIF metadata from a JPEG byte stream.
///
/// Malformed, non-JPEG, truncated or unsupported inputs yield an empty
/// [`ExifData`] without panicking.
#[must_use]
pub fn parse_exif(bytes: &[u8]) -> ExifData {
    let Some(tiff) = find_exif_tiff(bytes) else {
        return ExifData::default();
    };
    parse_tiff(tiff)
}

/// Reads basic EXIF metadata from a file, capped to the JPEG header region.
#[must_use]
pub fn read_exif(path: &Path) -> ExifData {
    const HEADER_LIMIT: u64 = 4 * 1024 * 1024;
    let Ok(file) = fs::File::open(path) else {
        return ExifData::default();
    };
    let mut bytes = Vec::new();
    if file.take(HEADER_LIMIT).read_to_end(&mut bytes).is_err() {
        return ExifData::default();
    }
    parse_exif(&bytes)
}

fn find_exif_tiff(bytes: &[u8]) -> Option<&[u8]> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }
    let mut pos = 2usize;
    while pos < bytes.len() {
        // Markers begin with one or more 0xFF fill bytes.
        if bytes[pos] != 0xFF {
            return None;
        }
        while pos < bytes.len() && bytes[pos] == 0xFF {
            pos += 1;
        }
        let marker = *bytes.get(pos)?;
        pos += 1;
        if marker == 0xD9 || marker == 0xDA {
            return None;
        }
        if marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            continue;
        }
        let length = u16::from_be_bytes([*bytes.get(pos)?, *bytes.get(pos + 1)?]) as usize;
        if length < 2 {
            return None;
        }
        let start = pos.checked_add(2)?;
        let end = pos.checked_add(length)?;
        if end > bytes.len() {
            return None;
        }
        let payload = &bytes[start..end];
        if marker == 0xE1 && payload.starts_with(b"Exif\0\0") {
            return payload.get(6..);
        }
        pos = end;
    }
    None
}

#[derive(Clone, Copy)]
enum Endian {
    Little,
    Big,
}

impl Endian {
    fn u16(self, bytes: &[u8], offset: usize) -> Option<u16> {
        let slice = bytes.get(offset..offset.checked_add(2)?)?;
        let array = [slice[0], slice[1]];
        Some(match self {
            Self::Little => u16::from_le_bytes(array),
            Self::Big => u16::from_be_bytes(array),
        })
    }

    fn u32(self, bytes: &[u8], offset: usize) -> Option<u32> {
        let slice = bytes.get(offset..offset.checked_add(4)?)?;
        let array = [slice[0], slice[1], slice[2], slice[3]];
        Some(match self {
            Self::Little => u32::from_le_bytes(array),
            Self::Big => u32::from_be_bytes(array),
        })
    }
}

fn parse_tiff(tiff: &[u8]) -> ExifData {
    if tiff.len() < 8 {
        return ExifData::default();
    }
    let endian = match &tiff[..2] {
        b"II" => Endian::Little,
        b"MM" => Endian::Big,
        _ => return ExifData::default(),
    };
    if endian.u16(tiff, 2) != Some(42) {
        return ExifData::default();
    }
    let Some(ifd0_offset) = endian.u32(tiff, 4).map(|value| value as usize) else {
        return ExifData::default();
    };
    let mut data = ExifData::default();
    let exif_offset = parse_ifd(tiff, endian, ifd0_offset, &mut data);
    if let Some(offset) = exif_offset {
        let _ = parse_ifd(tiff, endian, offset, &mut data);
    }
    data
}

fn parse_ifd(tiff: &[u8], endian: Endian, offset: usize, data: &mut ExifData) -> Option<usize> {
    let count = usize::from(endian.u16(tiff, offset)?);
    let entries_start = offset.checked_add(2)?;
    let available = tiff.len().saturating_sub(entries_start);
    let max_entries = available / 12;
    let count = count.min(max_entries);
    let mut exif_pointer = None;
    for index in 0..count {
        let entry = entries_start.checked_add(index.checked_mul(12)?)?;
        let tag = endian.u16(tiff, entry)?;
        let value_type = endian.u16(tiff, entry.checked_add(2)?)?;
        let component_count = endian.u32(tiff, entry.checked_add(4)?)? as usize;
        let value_field = entry.checked_add(8)?;
        match tag {
            0x8769 => {
                if let Some(pointer) = read_uint(tiff, endian, value_type, value_field) {
                    exif_pointer = usize::try_from(pointer).ok();
                }
            }
            0x010F => {
                if let Some(value) =
                    read_ascii(tiff, endian, value_type, component_count, value_field)
                {
                    data.make = Some(value);
                }
            }
            0x0110 => {
                if let Some(value) =
                    read_ascii(tiff, endian, value_type, component_count, value_field)
                {
                    data.model = Some(value);
                }
            }
            0x0112 => {
                if let Some(value) = read_uint(tiff, endian, value_type, value_field)
                    .and_then(|value| u16::try_from(value).ok())
                    && value != 0
                {
                    data.orientation = Some(value);
                }
            }
            0x9003 => {
                if let Some(value) =
                    read_ascii(tiff, endian, value_type, component_count, value_field)
                {
                    data.date_time_original = Some(value);
                }
            }
            0x829A => {
                if let Some(value) =
                    read_rational(tiff, endian, value_type, component_count, value_field)
                        .and_then(format_exposure_time)
                {
                    data.exposure_time = Some(value);
                }
            }
            0x829D => {
                if let Some(value) =
                    read_rational(tiff, endian, value_type, component_count, value_field)
                        .and_then(format_f_number)
                {
                    data.f_number = Some(value);
                }
            }
            0x8827 => {
                if let Some(value) = read_uint(tiff, endian, value_type, value_field)
                    .and_then(|value| u32::try_from(value).ok())
                    && value > 0
                {
                    data.iso = Some(value);
                }
            }
            _ => {}
        }
    }
    exif_pointer
}

fn type_size(value_type: u16) -> Option<usize> {
    match value_type {
        1 | 2 | 6 | 7 => Some(1),
        3 | 8 => Some(2),
        4 | 9 | 11 => Some(4),
        5 | 10 | 12 => Some(8),
        _ => None,
    }
}

fn value_bytes<'a>(
    bytes: &'a [u8],
    endian: Endian,
    value_type: u16,
    count: usize,
    value_field: usize,
) -> Option<&'a [u8]> {
    if count == 0 {
        return None;
    }
    let total = count.checked_mul(type_size(value_type)?)?;
    let start = if total <= 4 {
        value_field
    } else {
        usize::try_from(endian.u32(bytes, value_field)?).ok()?
    };
    bytes.get(start..start.checked_add(total)?)
}

fn read_uint(bytes: &[u8], endian: Endian, value_type: u16, value_field: usize) -> Option<u64> {
    let slice = value_bytes(bytes, endian, value_type, 1, value_field)?;
    match value_type {
        1 => Some(u64::from(*slice.first()?)),
        3 => Some(u64::from(endian.u16(slice, 0)?)),
        4 => Some(u64::from(endian.u32(slice, 0)?)),
        _ => None,
    }
}

fn read_ascii(
    bytes: &[u8],
    endian: Endian,
    value_type: u16,
    count: usize,
    value_field: usize,
) -> Option<String> {
    if value_type != 2 {
        return None;
    }
    let count = count.min(1024);
    let slice = value_bytes(bytes, endian, value_type, count, value_field)?;
    let end = slice
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(slice.len());
    let text = String::from_utf8_lossy(&slice[..end]);
    let trimmed = text.trim_matches(|ch: char| ch == '\0' || ch.is_control() || ch.is_whitespace());
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn read_rational(
    bytes: &[u8],
    endian: Endian,
    value_type: u16,
    count: usize,
    value_field: usize,
) -> Option<(i64, i64)> {
    let slice = value_bytes(bytes, endian, value_type, count, value_field)?;
    let (numerator, denominator) = match value_type {
        5 => (
            i64::from(endian.u32(slice, 0)?),
            i64::from(endian.u32(slice, 4)?),
        ),
        10 => (
            i64::from(endian.u32(slice, 0)? as i32),
            i64::from(endian.u32(slice, 4)? as i32),
        ),
        _ => return None,
    };
    if denominator == 0 {
        return None;
    }
    Some((numerator, denominator))
}

fn format_exposure_time((numerator, denominator): (i64, i64)) -> Option<String> {
    if numerator <= 0 || denominator <= 0 {
        return None;
    }
    let divisor = gcd(
        u32::try_from(numerator).ok()?,
        u32::try_from(denominator).ok()?,
    );
    let numerator = numerator / i64::from(divisor);
    let denominator = denominator / i64::from(divisor);
    let seconds = numerator as f64 / denominator as f64;
    if numerator == 1 && denominator > 1 {
        return Some(format!("1/{denominator} s"));
    }
    if seconds < 1.0 {
        let reciprocal = (denominator as f64 / numerator as f64).round() as i64;
        if reciprocal > 0 {
            return Some(format!("1/{reciprocal} s"));
        }
    }
    if (seconds - seconds.round()).abs() < 0.05 {
        Some(format!("{:.0} s", seconds))
    } else {
        Some(format!("{seconds:.1} s"))
    }
}

fn format_f_number((numerator, denominator): (i64, i64)) -> Option<String> {
    if numerator <= 0 || denominator <= 0 {
        return None;
    }
    let value = numerator as f64 / denominator as f64;
    if (value - value.round()).abs() < 0.05 {
        Some(format!("f/{value:.0}"))
    } else {
        Some(format!("f/{value:.1}"))
    }
}

/// Generation guard for one-shot GLib timers.
///
/// Arming returns a token; only the latest armed token is accepted, and
/// disarming/cancelling invalidates every previously issued token.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TimerGuard {
    generation: u64,
    armed: bool,
}

impl TimerGuard {
    /// Arms a new one-shot timer and returns its generation token.
    pub fn arm(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.armed = true;
        self.generation
    }

    /// Invalidates the current timer and every previously issued token.
    pub fn disarm(&mut self) {
        self.armed = false;
        self.generation = self.generation.wrapping_add(1);
    }

    /// Whether a timer is currently armed.
    #[must_use]
    pub fn is_armed(&self) -> bool {
        self.armed
    }

    /// Consumes the armed timer when `generation` is still current.
    pub fn accept(&mut self, generation: u64) -> bool {
        if self.armed && self.generation == generation {
            self.armed = false;
            self.generation = self.generation.wrapping_add(1);
            true
        } else {
            false
        }
    }
}

/// Toggle state of the image properties drawer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InfoPanelState {
    open: bool,
}

impl InfoPanelState {
    /// Creates a closed properties drawer.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the drawer is open.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Toggles the drawer and returns its new state.
    pub fn toggle(&mut self) -> bool {
        self.open = !self.open;
        self.open
    }

    /// Sets the drawer state and returns whether it changed.
    pub fn set_open(&mut self, open: bool) -> bool {
        let changed = self.open != open;
        self.open = open;
        changed
    }
}

/// Active state of the slideshow loop.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SlideshowState {
    active: bool,
}

impl SlideshowState {
    /// Creates a stopped slideshow.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the slideshow is currently advancing.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Starts the slideshow; returns whether it changed from stopped.
    pub fn start(&mut self) -> bool {
        let changed = !self.active;
        self.active = true;
        changed
    }

    /// Stops the slideshow; returns whether it changed from active.
    pub fn stop(&mut self) -> bool {
        let changed = self.active;
        self.active = false;
        changed
    }

    /// Toggles the slideshow; returns its new active state.
    pub fn toggle(&mut self) -> bool {
        self.active = !self.active;
        self.active
    }

    /// Stops the slideshow for Escape, Space or manual navigation.
    ///
    /// Returns whether the slideshow was active before the stop.
    pub fn stop_for_user_action(&mut self) -> bool {
        self.stop()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let count = COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "delima-viewer-{tag}-{}-{nanos}-{count}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn touch(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, b"fixture").expect("write fixture");
        path
    }

    #[test]
    fn image_extensions_are_case_insensitive_and_exact() {
        assert!(is_image_path(Path::new("photo.PNG")));
        assert!(is_image_path(Path::new("a/b/pic.jpeg")));
        assert!(is_image_path(Path::new("icon.Ico")));
        assert!(!is_image_path(Path::new("notes.txt")));
        assert!(!is_image_path(Path::new("png")));
        assert!(!is_image_path(Path::new("archive.tar.gz")));
    }

    #[test]
    fn natural_sort_orders_digit_runs_numerically() {
        assert_eq!(natural_cmp("img2.png", "img10.png"), Ordering::Less);
        assert_eq!(natural_cmp("img10.png", "img2.png"), Ordering::Greater);
        assert_eq!(natural_cmp("IMG2.png", "img2.png"), Ordering::Less);
        assert_eq!(natural_cmp("img02.png", "img2.png"), Ordering::Less);
        assert_eq!(natural_cmp("a1b2", "a1b10"), Ordering::Less);
        assert_eq!(natural_cmp("same", "same"), Ordering::Equal);
    }

    #[test]
    fn scanner_discovers_siblings_and_sorts_naturally() {
        let dir = temp_dir("scan");
        for name in ["10.png", "2.png", "1.jpg", "b.PNG", "A.webp", "3.svg"] {
            touch(&dir, name);
        }
        touch(&dir, "notes.txt");
        fs::create_dir_all(dir.join("folder.png")).expect("create directory fixture");

        let names: Vec<String> = scan_images(&dir)
            .iter()
            .map(|path| {
                path.file_name()
                    .expect("file name")
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(
            names,
            vec!["1.jpg", "2.png", "3.svg", "10.png", "A.webp", "b.PNG"]
        );
        fs::remove_dir_all(&dir).expect("remove temp dir");
    }

    #[test]
    fn library_opens_file_and_wraps_navigation() {
        let dir = temp_dir("nav");
        let b = touch(&dir, "b.png");
        touch(&dir, "a.png");
        touch(&dir, "c.png");

        let mut library = Library::open(&b);
        assert_eq!(library.len(), 3);
        assert_eq!(library.index(), 1);
        assert_eq!(library.current(), Some(b.as_path()));

        assert!(library.step(1));
        assert_eq!(
            library.current().and_then(Path::file_name),
            Some(OsStr::new("c.png"))
        );
        assert!(library.step(1));
        assert_eq!(
            library.current().and_then(Path::file_name),
            Some(OsStr::new("a.png"))
        );
        assert!(library.step(-1));
        assert_eq!(
            library.current().and_then(Path::file_name),
            Some(OsStr::new("c.png"))
        );

        fs::remove_dir_all(&dir).expect("remove temp dir");

        let single_dir = temp_dir("lone");
        let single = touch(&single_dir, "only.png");
        let mut lone = Library::open(&single);
        assert_eq!(lone.len(), 1);
        assert!(!lone.step(1));
        assert!(!lone.step(-1));
        fs::remove_dir_all(&single_dir).expect("remove temp dir");
    }

    #[test]
    fn library_open_directory_selects_first_image() {
        let dir = temp_dir("dir");
        touch(&dir, "10.png");
        touch(&dir, "2.png");
        let library = Library::open(&dir);
        assert_eq!(
            library.current().and_then(Path::file_name),
            Some(OsStr::new("2.png"))
        );
        fs::remove_dir_all(&dir).expect("remove temp dir");
    }

    #[test]
    fn library_inserts_unknown_file_for_error_reporting() {
        let dir = temp_dir("insert");
        touch(&dir, "a.png");
        let raw = touch(&dir, "notes.txt");
        let library = Library::open(&raw);
        assert_eq!(library.len(), 2);
        assert_eq!(library.current(), Some(raw.as_path()));
        fs::remove_dir_all(&dir).expect("remove temp dir");
    }

    #[test]
    fn removing_current_advances_to_next_then_previous() {
        let dir = temp_dir("remove");
        touch(&dir, "a.png");
        let b = touch(&dir, "b.png");
        touch(&dir, "c.png");

        let mut library = Library::open(&b);
        assert_eq!(library.remove_current(), Some(b));
        assert_eq!(
            library.current().and_then(Path::file_name),
            Some(OsStr::new("c.png")),
            "removing a middle item advances to the next image"
        );
        library.remove_current();
        assert_eq!(
            library.current().and_then(Path::file_name),
            Some(OsStr::new("a.png")),
            "removing the last item falls back to the previous image"
        );
        library.remove_current();
        assert!(library.is_empty());
        assert_eq!(library.current(), None);
        assert_eq!(library.remove_current(), None);
        fs::remove_dir_all(&dir).expect("remove temp dir");
    }

    #[test]
    fn transform_rotations_and_flips_form_a_closed_group() {
        let size = (4u32, 3u32);
        let mut identity = Transform::default();
        for _ in 0..4 {
            identity = identity.rotate_right();
        }
        assert_eq!(identity, Transform::default());
        assert_eq!(
            Transform::default().rotate_right().rotate_left(),
            Transform::default()
        );

        assert_eq!(
            Transform::default().rotate_right().output_size(size),
            (3, 4)
        );
        assert_eq!(
            Transform::default()
                .rotate_right()
                .rotate_right()
                .output_size(size),
            (4, 3)
        );

        let flipped = Transform::default().flip_horizontal();
        assert_eq!(flipped.flipped(), true);
        assert_eq!(flipped.flip_horizontal(), Transform::default());
        assert_eq!(
            Transform::default().flip_vertical().flip_vertical(),
            Transform::default()
        );
        assert_eq!(
            Transform::default()
                .rotate_right()
                .flip_horizontal()
                .flip_horizontal(),
            Transform::default().rotate_right()
        );
    }

    #[test]
    fn transform_map_point_matches_display_operations() {
        let size = (5u32, 3u32);
        let points = [(0u32, 0u32), (4, 0), (0, 2), (4, 2), (2, 1)];
        for rotation in 0..4u8 {
            for flipped in [false, true] {
                let mut transform = Transform::default();
                for _ in 0..rotation {
                    transform = transform.rotate_right();
                }
                if flipped {
                    transform = transform.flip_horizontal();
                }
                let out = transform.output_size(size);
                for &point in &points {
                    let mapped = transform.map_point(point, size);

                    let hflip = transform.flip_horizontal().map_point(point, size);
                    assert_eq!(hflip, (out.0 - 1 - mapped.0, mapped.1));

                    let vflip = transform.flip_vertical().map_point(point, size);
                    assert_eq!(vflip, (mapped.0, out.1 - 1 - mapped.1));

                    let cw = transform.rotate_right().map_point(point, size);
                    assert_eq!(cw, (out.1 - 1 - mapped.1, mapped.0));

                    let ccw = transform.rotate_left().map_point(point, size);
                    assert_eq!(ccw, (mapped.1, out.0 - 1 - mapped.0));
                }
            }
        }
    }

    #[test]
    fn fit_scale_respects_the_tighter_axis() {
        assert_eq!(fit_scale(800.0, 600.0, 1600.0, 1200.0), 0.5);
        assert_eq!(fit_scale(800.0, 600.0, 3200.0, 600.0), 0.25);
        assert_eq!(fit_scale(400.0, 800.0, 200.0, 100.0), 2.0);
        assert_eq!(fit_scale(0.0, 600.0, 100.0, 100.0), 1.0);
        assert_eq!(fit_scale(800.0, 600.0, 0.0, 100.0), 1.0);
    }

    #[test]
    fn zoom_is_clamped_and_steps_are_reversible() {
        assert_eq!(clamp_scale(0.0001), MIN_ZOOM);
        assert_eq!(clamp_scale(100.0), MAX_ZOOM);
        assert_eq!(clamp_scale(f64::NAN), 1.0);
        assert_eq!(clamp_scale(-1.0), 1.0);
        assert_eq!(clamp_scale(1.0), 1.0);

        let zoomed = step_zoom_in(1.0);
        assert!(zoomed > 1.0);
        assert!((step_zoom_out(zoomed) - 1.0).abs() < 1.0e-9);
        assert_eq!(step_zoom_in(MAX_ZOOM), MAX_ZOOM);
        assert_eq!(step_zoom_out(MIN_ZOOM), MIN_ZOOM);
    }

    #[test]
    fn slider_mapping_is_logarithmic_and_round_trips() {
        assert_eq!(slider_to_zoom(0.0), MIN_ZOOM);
        assert_eq!(slider_to_zoom(100.0), MAX_ZOOM);
        assert_eq!(slider_to_zoom(-50.0), MIN_ZOOM);
        assert_eq!(slider_to_zoom(500.0), MAX_ZOOM);
        assert_eq!(slider_to_zoom(f64::NAN), MIN_ZOOM);
        for scale in [MIN_ZOOM, 0.25, 0.5, 1.0, 2.5, 8.0, MAX_ZOOM] {
            let round_trip = slider_to_zoom(zoom_to_slider(scale));
            assert!(
                (round_trip - scale).abs() < 1.0e-9,
                "round trip failed for {scale}: {round_trip}"
            );
        }
    }

    #[test]
    fn scroll_zoom_moves_in_the_expected_direction() {
        assert_eq!(apply_scroll_zoom(1.0, 0.0), 1.0);
        assert!(apply_scroll_zoom(1.0, -1.0) > 1.0);
        assert!(apply_scroll_zoom(1.0, 1.0) < 1.0);
        assert_eq!(apply_scroll_zoom(MAX_ZOOM, -8.0), MAX_ZOOM);
        assert_eq!(apply_scroll_zoom(MIN_ZOOM, 8.0), MIN_ZOOM);
        assert_eq!(apply_scroll_zoom(1.0, f64::NAN), 1.0);
    }

    #[test]
    fn pan_is_clamped_to_the_viewport_overlap() {
        assert_eq!(
            clamp_pan((100.0, -100.0), (400.0, 300.0), (800.0, 600.0)),
            (0.0, 0.0)
        );
        assert_eq!(
            clamp_pan((500.0, -500.0), (1600.0, 1200.0), (800.0, 600.0)),
            (400.0, -300.0)
        );
        assert_eq!(
            clamp_pan((f64::NAN, 50.0), (1600.0, 1200.0), (800.0, 600.0)),
            (0.0, 50.0)
        );
        assert_eq!(
            clamp_pan((10.0, 10.0), (400.0, 300.0), (0.0, 0.0)),
            (0.0, 0.0)
        );
    }

    #[test]
    fn centered_rect_centers_and_pans() {
        assert_eq!(
            centered_rect((800.0, 600.0), (400.0, 300.0), (0.0, 0.0)),
            (200.0, 150.0, 400.0, 300.0)
        );
        let (x, y, w, h) = centered_rect((800.0, 600.0), (1600.0, 1200.0), (1000.0, -1000.0));
        assert_eq!((x, y, w, h), (0.0, -600.0, 1600.0, 1200.0));
    }

    #[test]
    fn file_sizes_are_formatted_in_binary_units() {
        assert_eq!(format_file_size(0), "0 B");
        assert_eq!(format_file_size(1023), "1023 B");
        assert_eq!(format_file_size(1024), "1.0 KiB");
        assert_eq!(format_file_size(1536), "1.5 KiB");
        assert_eq!(format_file_size(1024 * 1024), "1.0 MiB");
        assert_eq!(format_file_size(1024 * 1024 * 1024), "1.0 GiB");
    }

    #[test]
    fn raster_formats_and_save_targets_resolve() {
        assert_eq!(save_format_for_path(Path::new("photo.JPG")), Some("jpeg"));
        assert_eq!(save_format_for_path(Path::new("photo.png")), Some("png"));
        assert_eq!(save_format_for_path(Path::new("vector.svg")), None);
        let (target, format) = resolve_save_target(Path::new("/tmp/drawing.txt"));
        assert_eq!(target, PathBuf::from("/tmp/drawing.png"));
        assert_eq!(format, "png");
        let (target, format) = resolve_save_target(Path::new("/tmp/copy.webp"));
        assert_eq!(target, PathBuf::from("/tmp/copy.webp"));
        assert_eq!(format, "webp");
        let (target, format) = resolve_save_target(Path::new("/tmp/noext"));
        assert_eq!(target, PathBuf::from("/tmp/noext.png"));
        assert_eq!(format, "png");
    }

    fn push_u16_le(bytes: &mut Vec<u8>, value: u16) {
        bytes.extend_from_slice(&value.to_le_bytes());
    }

    fn push_u32_le(bytes: &mut Vec<u8>, value: u32) {
        bytes.extend_from_slice(&value.to_le_bytes());
    }

    fn push_entry_le(bytes: &mut Vec<u8>, tag: u16, value_type: u16, count: u32, value: [u8; 4]) {
        push_u16_le(bytes, tag);
        push_u16_le(bytes, value_type);
        push_u32_le(bytes, count);
        bytes.extend_from_slice(&value);
    }

    fn sample_exif_tiff() -> Vec<u8> {
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II");
        push_u16_le(&mut tiff, 42);
        push_u32_le(&mut tiff, 8);

        // IFD0 at offset 8: 4 entries.
        let make_offset = 62u32;
        let model_offset = 68u32;
        let exif_offset = 75u32;
        push_u16_le(&mut tiff, 4);
        push_entry_le(&mut tiff, 0x010F, 2, 6, make_offset.to_le_bytes());
        push_entry_le(&mut tiff, 0x0110, 2, 7, model_offset.to_le_bytes());
        push_entry_le(&mut tiff, 0x0112, 3, 1, [6, 0, 0, 0]);
        push_entry_le(&mut tiff, 0x8769, 4, 1, exif_offset.to_le_bytes());
        push_u32_le(&mut tiff, 0);

        tiff.extend_from_slice(b"Apple\0");
        tiff.extend_from_slice(b"iPhone\0");

        let date_offset = 129u32;
        let exposure_offset = 149u32;
        let aperture_offset = 157u32;
        // ExifIFD at offset 75: 4 entries.
        push_u16_le(&mut tiff, 4);
        push_entry_le(&mut tiff, 0x9003, 2, 20, date_offset.to_le_bytes());
        push_entry_le(&mut tiff, 0x829A, 5, 1, exposure_offset.to_le_bytes());
        push_entry_le(&mut tiff, 0x829D, 5, 1, aperture_offset.to_le_bytes());
        push_entry_le(&mut tiff, 0x8827, 3, 1, [100, 0, 0, 0]);
        push_u32_le(&mut tiff, 0);

        tiff.extend_from_slice(b"2024:05:06 07:08:09\0");
        push_u32_le(&mut tiff, 1);
        push_u32_le(&mut tiff, 125);
        push_u32_le(&mut tiff, 28);
        push_u32_le(&mut tiff, 10);
        tiff
    }

    fn wrap_jpeg_app1(tiff: &[u8]) -> Vec<u8> {
        let mut payload = b"Exif\0\0".to_vec();
        payload.extend_from_slice(tiff);
        let mut jpeg = vec![0xFF, 0xD8];
        // A leading APP0 segment exercises marker skipping.
        jpeg.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00]);
        jpeg.extend_from_slice(&[0xFF, 0xE1]);
        jpeg.extend_from_slice(&(u16::try_from(payload.len() + 2).expect("len")).to_be_bytes());
        jpeg.extend_from_slice(&payload);
        jpeg.extend_from_slice(&[0xFF, 0xD9]);
        jpeg
    }

    #[test]
    fn megapixels_and_aspect_ratio_are_simplified() {
        assert!((megapixels(4000, 3000) - 12.0).abs() < 1.0e-9);
        assert_eq!(format_megapixels(4000, 3000), "12.0 MP");
        assert_eq!(format_megapixels(640, 480), "0.31 MP");
        assert_eq!(simplified_aspect_ratio(1920, 1080), Some((16, 9)));
        assert_eq!(simplified_aspect_ratio(800, 600), Some((4, 3)));
        assert_eq!(simplified_aspect_ratio(1000, 1000), Some((1, 1)));
        assert_eq!(simplified_aspect_ratio(0, 600), None);
        assert_eq!(format_aspect_ratio(1920, 1080), "16:9");
        assert_eq!(format_aspect_ratio(1366, 768), "683:384");
        assert_eq!(format_aspect_ratio(0, 600), "—");
    }

    #[test]
    fn image_format_labels_follow_extensions() {
        assert_eq!(image_format_label(Path::new("a.PNG")), "PNG");
        assert_eq!(image_format_label(Path::new("a.jpeg")), "JPEG");
        assert_eq!(image_format_label(Path::new("a.webp")), "WebP");
        assert_eq!(image_format_label(Path::new("a.noext")), "NOEXT");
        assert_eq!(image_format_label(Path::new("noext")), "Unknown");
    }

    #[test]
    fn minimal_jpeg_exif_parses_ifd0_and_exif_ifd() {
        let jpeg = wrap_jpeg_app1(&sample_exif_tiff());
        let exif = parse_exif(&jpeg);
        assert_eq!(exif.make.as_deref(), Some("Apple"));
        assert_eq!(exif.model.as_deref(), Some("iPhone"));
        assert_eq!(
            exif.date_time_original.as_deref(),
            Some("2024:05:06 07:08:09")
        );
        assert_eq!(exif.orientation, Some(6));
        assert_eq!(orientation_label(6), Some("Rotate 90° CW"));
        assert_eq!(exif.exposure_time.as_deref(), Some("1/125 s"));
        assert_eq!(exif.f_number.as_deref(), Some("f/2.8"));
        assert_eq!(exif.iso, Some(100));
        assert!(!exif.is_empty());
    }

    #[test]
    fn big_endian_inline_ascii_exif_parses() {
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"MM");
        tiff.extend_from_slice(&42u16.to_be_bytes());
        tiff.extend_from_slice(&8u32.to_be_bytes());
        tiff.extend_from_slice(&1u16.to_be_bytes());
        tiff.extend_from_slice(&0x010Fu16.to_be_bytes());
        tiff.extend_from_slice(&2u16.to_be_bytes());
        tiff.extend_from_slice(&3u32.to_be_bytes());
        tiff.extend_from_slice(b"Ab\0\0");
        tiff.extend_from_slice(&0u32.to_be_bytes());
        let jpeg = wrap_jpeg_app1(&tiff);
        let exif = parse_exif(&jpeg);
        assert_eq!(exif.make.as_deref(), Some("Ab"));
        assert_eq!(exif.model, None);
        assert_eq!(exif.orientation, None);
    }

    #[test]
    fn malformed_or_non_jpeg_exif_is_safe_and_empty() {
        assert!(parse_exif(&[]).is_empty());
        assert!(parse_exif(b"not a jpeg at all").is_empty());
        assert!(parse_exif(&[0xFF, 0xD8, 0xFF, 0xD9]).is_empty());
        assert!(parse_exif(&[0xFF, 0xD8, 0xFF, 0xE1, 0x00]).is_empty());
        assert!(parse_exif(&[0xFF, 0xD8, 0xFF, 0xE1, 0x00, 0x01, 0xFF, 0xD9]).is_empty());

        let truncated = wrap_jpeg_app1(&sample_exif_tiff()[..10]);
        assert!(parse_exif(&truncated).is_empty());

        let mut bad_magic = sample_exif_tiff();
        bad_magic[2] = 0x01;
        assert!(parse_exif(&wrap_jpeg_app1(&bad_magic)).is_empty());

        let bad_order = b"XX\x2a\x00\x08\x00\x00\x00".to_vec();
        assert!(parse_exif(&wrap_jpeg_app1(&bad_order)).is_empty());

        // Absurd IFD entry count must be clipped to the available bytes.
        let mut absurd = Vec::new();
        absurd.extend_from_slice(b"II");
        push_u16_le(&mut absurd, 42);
        push_u32_le(&mut absurd, 8);
        push_u16_le(&mut absurd, 0xFFFF);
        assert!(parse_exif(&wrap_jpeg_app1(&absurd)).is_empty());

        // A zero denominator is ignored instead of dividing by zero.
        let mut zero_den = sample_exif_tiff();
        let exposure_payload = 149usize;
        zero_den[exposure_payload..exposure_payload + 8].fill(0);
        let exif = parse_exif(&wrap_jpeg_app1(&zero_den));
        assert_eq!(exif.exposure_time, None);
        assert_eq!(exif.make.as_deref(), Some("Apple"));

        // Out-of-range value offsets and non-EXIF APP1 payloads stay safe.
        let mut bad_offset = Vec::new();
        bad_offset.extend_from_slice(b"II");
        push_u16_le(&mut bad_offset, 42);
        push_u32_le(&mut bad_offset, 8);
        push_u16_le(&mut bad_offset, 1);
        push_entry_le(&mut bad_offset, 0x010F, 2, 6, 0xFFFF_FF00u32.to_le_bytes());
        push_u32_le(&mut bad_offset, 0);
        assert!(parse_exif(&wrap_jpeg_app1(&bad_offset)).is_empty());
        let non_exif = vec![
            0xFF, 0xD8, 0xFF, 0xE1, 0x00, 0x08, b'X', b'M', b'P', 0, 0, 0,
        ];
        assert!(parse_exif(&non_exif).is_empty());
        assert!(read_exif(Path::new("/definitely/not/a/real/file.jpg")).is_empty());
    }

    #[test]
    fn timer_guard_accepts_only_the_latest_armed_token() {
        let mut guard = TimerGuard::default();
        assert!(!guard.is_armed());
        let first = guard.arm();
        assert!(guard.is_armed());
        assert!(guard.accept(first));
        assert!(!guard.is_armed());
        assert!(!guard.accept(first));

        let cancelled = guard.arm();
        guard.disarm();
        assert!(!guard.is_armed());
        assert!(!guard.accept(cancelled));

        let current = guard.arm();
        assert!(!guard.accept(cancelled));
        assert!(guard.is_armed());
        assert!(guard.accept(current));
    }

    #[test]
    fn info_panel_and_slideshow_state_transitions() {
        let mut info = InfoPanelState::new();
        assert!(!info.is_open());
        assert!(info.toggle());
        assert!(info.is_open());
        assert!(!info.set_open(true));
        assert!(info.set_open(false));
        assert!(!info.is_open());
        assert!(info.toggle());
        assert!(info.is_open());
        assert!(!info.toggle());
        assert!(!info.is_open());

        let mut slideshow = SlideshowState::new();
        assert!(!slideshow.is_active());
        assert!(!slideshow.stop());
        assert!(slideshow.start());
        assert!(!slideshow.start());
        assert!(slideshow.is_active());
        assert!(slideshow.stop_for_user_action());
        assert!(!slideshow.is_active());
        assert!(!slideshow.stop_for_user_action());
        assert!(slideshow.toggle());
        assert!(slideshow.is_active());
        assert!(!slideshow.toggle());
        assert!(!slideshow.is_active());
    }
}
