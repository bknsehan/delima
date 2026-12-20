//! Recent documents, user config and pure view math for `delima-reader`.
//!
//! Recent documents live under `$XDG_STATE_HOME/delima/reader-recent.conf`
//! and reader preferences under `$XDG_CONFIG_HOME/delima/reader.conf`. Writes
//! go through a temporary sibling and an atomic rename.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Maximum number of recent documents kept on disk.
pub const MAX_RECENT: usize = 10;

/// Lowest allowed zoom factor (10%).
pub const MIN_ZOOM: f64 = 0.1;
/// Highest allowed zoom factor (800%).
pub const MAX_ZOOM: f64 = 8.0;
/// Discrete zoom stops used by Ctrl+Plus / Ctrl+Minus.
pub const ZOOM_STEPS: [f64; 15] = [
    0.25, 0.33, 0.5, 0.67, 0.75, 0.8, 0.9, 1.0, 1.25, 1.5, 2.0, 2.5, 3.0, 4.0, 8.0,
];
/// CSS pixels per PDF point at 100% (96 DPI on a 72 DPI PDF coordinate grid).
pub const CSS_PX_PER_POINT: f64 = 96.0 / 72.0;
/// Default fallback page size (A4 in PostScript points).
pub const DEFAULT_PAGE_WIDTH_PT: f64 = 595.28;
/// Default fallback page height (A4 in PostScript points).
pub const DEFAULT_PAGE_HEIGHT_PT: f64 = 841.89;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn derive_base(
    xdg_value: Option<OsString>,
    home: Option<OsString>,
    xdg_fallback: &str,
    home_fallback: &[&str],
) -> PathBuf {
    if let Some(value) = xdg_value
        && !value.is_empty()
    {
        return PathBuf::from(value);
    }
    if let Some(home) = home
        && !home.is_empty()
    {
        let mut path = PathBuf::from(home);
        for segment in home_fallback {
            path.push(segment);
        }
        return path;
    }
    PathBuf::from("~").join(xdg_fallback)
}

/// `$XDG_STATE_HOME/delima` (or `~/.local/state/delima`).
#[must_use]
pub fn state_dir() -> PathBuf {
    derive_base(
        env::var_os("XDG_STATE_HOME"),
        env::var_os("HOME"),
        ".local/state",
        &[".local", "state"],
    )
    .join("delima")
}

/// `$XDG_CONFIG_HOME/delima` (or `~/.config/delima`).
#[must_use]
pub fn config_dir() -> PathBuf {
    derive_base(
        env::var_os("XDG_CONFIG_HOME"),
        env::var_os("HOME"),
        ".config",
        &[".config"],
    )
    .join("delima")
}

/// `$XDG_STATE_HOME/delima/reader-recent.conf`.
#[must_use]
pub fn recent_path() -> PathBuf {
    state_dir().join("reader-recent.conf")
}

/// `$XDG_CONFIG_HOME/delima/reader.conf`.
#[must_use]
pub fn settings_path() -> PathBuf {
    config_dir().join("reader.conf")
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(output, "{byte:02x}");
    }
    output
}

fn hex_decode(input: &str) -> Option<Vec<u8>> {
    let input = input.trim();
    if input.len() % 2 != 0 {
        return None;
    }
    let mut output = Vec::with_capacity(input.len() / 2);
    for chunk in input.as_bytes().chunks(2) {
        let text = std::str::from_utf8(chunk).ok()?;
        output.push(u8::from_str_radix(text, 16).ok()?);
    }
    Some(output)
}

fn encode_path(path: &Path) -> String {
    // Unix paths are arbitrary bytes, but to_string_lossy covers the normal
    // UTF-8 case and keeps the file readable when decoded.
    hex_encode(path.to_string_lossy().as_bytes())
}

fn decode_path(value: &str) -> Option<PathBuf> {
    let bytes = hex_decode(value)?;
    let text = String::from_utf8(bytes).ok()?;
    if text.is_empty() {
        None
    } else {
        Some(PathBuf::from(text))
    }
}

/// Parses the persisted recent-document file.
///
/// Each entry is `path=<hex-encoded UTF-8 path>`; blank lines and `#` comments
/// are ignored, duplicates are dropped, and the list is capped to
/// [`MAX_RECENT`].
#[must_use]
pub fn parse_recent(text: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some(encoded) = trimmed.strip_prefix("path=") else {
            continue;
        };
        let Some(path) = decode_path(encoded) else {
            continue;
        };
        if !paths.contains(&path) {
            paths.push(path);
        }
        if paths.len() >= MAX_RECENT {
            break;
        }
    }
    paths
}

/// Serializes recent paths as a stable, newline-safe file.
#[must_use]
pub fn serialize_recent(paths: &[PathBuf]) -> String {
    let mut text = String::from("# Reader recent documents\n");
    for path in paths.iter().take(MAX_RECENT) {
        text.push_str("path=");
        text.push_str(&encode_path(path));
        text.push('\n');
    }
    text
}

/// Moves `path` to the front, deduplicating and capping the list.
pub fn push_recent(paths: &mut Vec<PathBuf>, path: &Path) {
    paths.retain(|existing| existing != path);
    paths.insert(0, path.to_path_buf());
    paths.truncate(MAX_RECENT);
}

/// Loads recent paths from `path`, keeping only files that still exist.
#[must_use]
pub fn load_recent_from(path: &Path) -> Vec<PathBuf> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    parse_recent(&text)
        .into_iter()
        .filter(|entry| entry.is_file())
        .take(MAX_RECENT)
        .collect()
}

/// Saves recent paths atomically, creating the state directory when needed.
pub fn save_recent_to(path: &Path, paths: &[PathBuf]) -> Result<(), String> {
    atomic_write(path, serialize_recent(paths).as_bytes())
}

/// Persistent reader preferences stored in `$XDG_CONFIG_HOME/delima/reader.conf`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReaderSettings {
    /// Folder of the most recently opened document, used by Open Document….
    pub last_dir: Option<PathBuf>,
}

/// Loads reader settings; a missing or malformed file yields defaults.
#[must_use]
pub fn load_settings(path: &Path) -> ReaderSettings {
    let Ok(text) = fs::read_to_string(path) else {
        return ReaderSettings::default();
    };
    let mut settings = ReaderSettings::default();
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() == "last_dir" {
            settings.last_dir = decode_path(value);
        }
    }
    settings
}

/// Saves reader settings atomically.
pub fn save_settings(path: &Path, settings: &ReaderSettings) -> Result<(), String> {
    let mut text = String::from("# Reader settings\n");
    if let Some(dir) = &settings.last_dir {
        text.push_str("last_dir=");
        text.push_str(&encode_path(dir));
        text.push('\n');
    }
    atomic_write(path, text.as_bytes())
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("Could not create {}: {error}", parent.display()))?;
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let unique = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(
        ".{file_name}.tmp-{}-{unique}",
        std::process::id()
    ));
    if let Err(error) = fs::write(&tmp, bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("Could not write {}: {error}", tmp.display()));
    }
    if let Err(error) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("Could not replace {}: {error}", path.display()));
    }
    Ok(())
}

/// Zoom reset / step helpers -------------------------------------------------

/// Clamps a zoom factor to the supported range, mapping invalid values to 100%.
#[must_use]
pub fn clamp_zoom(zoom: f64) -> f64 {
    if !zoom.is_finite() || zoom <= 0.0 {
        1.0
    } else {
        zoom.clamp(MIN_ZOOM, MAX_ZOOM)
    }
}

/// Converts PDF points to CSS pixels at 100% zoom.
#[must_use]
pub fn pt_to_css_px(points: f64) -> f64 {
    points * CSS_PX_PER_POINT
}

/// Applies a viewer rotation (in degrees, any sign) to page dimensions.
#[must_use]
pub fn rotated_dimensions(width_pt: f64, height_pt: f64, rotation_deg: i32) -> (f64, f64) {
    let normalized = rotation_deg.rem_euclid(360);
    if normalized % 180 == 90 {
        (height_pt, width_pt)
    } else {
        (width_pt, height_pt)
    }
}

/// Normalizes a rotation to 0, 90, 180 or 270 degrees.
#[must_use]
pub fn normalize_rotation(rotation_deg: i32) -> u16 {
    let steps = (rotation_deg.rem_euclid(360) + 45) / 90;
    ((steps % 4) * 90) as u16
}

/// Adds 90° clockwise to a normalized rotation.
#[must_use]
pub fn rotate_clockwise(rotation_deg: u16) -> u16 {
    (rotation_deg + 90) % 360
}

/// Computes the zoom that fits the rotated page width into `viewport_width`.
#[must_use]
pub fn fit_width_zoom(
    viewport_width: f64,
    page_width_pt: f64,
    page_height_pt: f64,
    rotation_deg: i32,
) -> f64 {
    if !viewport_width.is_finite() || viewport_width <= 0.0 {
        return 1.0;
    }
    let (width_pt, _) = rotated_dimensions(page_width_pt, page_height_pt, rotation_deg);
    let width_px = pt_to_css_px(width_pt);
    if !width_px.is_finite() || width_px <= 0.0 {
        return 1.0;
    }
    clamp_zoom(viewport_width / width_px)
}

/// Computes the zoom that fits the whole rotated page inside the viewport.
#[must_use]
pub fn fit_page_zoom(
    viewport_width: f64,
    viewport_height: f64,
    page_width_pt: f64,
    page_height_pt: f64,
    rotation_deg: i32,
) -> f64 {
    if !viewport_width.is_finite()
        || !viewport_height.is_finite()
        || viewport_width <= 0.0
        || viewport_height <= 0.0
    {
        return 1.0;
    }
    let (width_pt, height_pt) = rotated_dimensions(page_width_pt, page_height_pt, rotation_deg);
    let width_px = pt_to_css_px(width_pt);
    let height_px = pt_to_css_px(height_pt);
    if !width_px.is_finite() || !height_px.is_finite() || width_px <= 0.0 || height_px <= 0.0 {
        return 1.0;
    }
    clamp_zoom((viewport_width / width_px).min(viewport_height / height_px))
}

/// Next discrete zoom stop above `current`.
#[must_use]
pub fn zoom_in(current: f64) -> f64 {
    ZOOM_STEPS
        .iter()
        .copied()
        .find(|step| *step > current + 0.001)
        .unwrap_or(MAX_ZOOM)
}

/// Next discrete zoom stop below `current`.
#[must_use]
pub fn zoom_out(current: f64) -> f64 {
    ZOOM_STEPS
        .iter()
        .rev()
        .copied()
        .find(|step| *step < current - 0.001)
        .unwrap_or(MIN_ZOOM)
}

/// Formats a zoom factor as a rounded percentage.
#[must_use]
pub fn format_zoom(zoom: f64) -> String {
    let percent = (clamp_zoom(zoom) * 100.0).round();
    format!("{percent:.0}%")
}

/// Chooses the Poppler raster DPI for a zoom and display scale factor.
///
/// At 100% on a 1x display this is 96 DPI; HiDPI displays multiply by their
/// scale factor so pages stay crisp.
#[must_use]
pub fn render_dpi(zoom: f64, scale_factor: i32) -> u32 {
    let scale = f64::from(scale_factor.max(1));
    (96.0 * clamp_zoom(zoom) * scale)
        .ceil()
        .clamp(48.0, 600.0) as u32
}

/// CSS size of a page at `zoom`, accounting for viewer rotation.
#[must_use]
pub fn page_css_size(
    page_width_pt: f64,
    page_height_pt: f64,
    rotation_deg: i32,
    zoom: f64,
) -> (f64, f64) {
    let (width_pt, height_pt) = rotated_dimensions(page_width_pt, page_height_pt, rotation_deg);
    let zoom = clamp_zoom(zoom);
    (pt_to_css_px(width_pt) * zoom, pt_to_css_px(height_pt) * zoom)
}

/// Clamps a 1-based page number into `1..=total` (0 when the document is empty).
#[must_use]
pub fn clamp_page(page: u32, total: u32) -> u32 {
    if total == 0 {
        0
    } else {
        page.max(1).min(total)
    }
}

/// Parses an editable page entry such as `3`, ` 03 ` or `3 / 10`.
#[must_use]
pub fn parse_page_input(input: &str, total: u32) -> Option<u32> {
    if total == 0 {
        return None;
    }
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let head = trimmed.split('/').next()?.trim();
    let page: u32 = head.parse().ok()?;
    Some(clamp_page(page, total))
}

/// Next page, clamped to the last page.
#[must_use]
pub fn next_page(page: u32, total: u32) -> u32 {
    clamp_page(page.saturating_add(1), total)
}

/// Previous page, clamped to the first page.
#[must_use]
pub fn previous_page(page: u32, total: u32) -> u32 {
    if total == 0 {
        0
    } else {
        page.saturating_sub(1).max(1)
    }
}

/// How zoom is controlled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FitMode {
    /// User-selected zoom factor.
    Free,
    /// Zoom recomputed to fit the page width.
    FitWidth,
    /// Zoom recomputed to fit the whole page.
    FitPage,
}

impl FitMode {
    /// Stable label used for tooltips and tests.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Free => "Custom",
            Self::FitWidth => "Fit Width",
            Self::FitPage => "Fit Page",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0);
            let path = env::temp_dir().join(format!(
                "delima-reader-state-{tag}-{}-{nonce}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("temp dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn derives_paths_from_xdg_environment() {
        let base = derive_base(
            Some(OsString::from("/custom/state")),
            Some(OsString::from("/home/user")),
            ".local/state",
            &[".local", "state"],
        );
        assert_eq!(base, PathBuf::from("/custom/state"));
        let home = derive_base(
            None,
            Some(OsString::from("/home/user")),
            ".local/state",
            &[".local", "state"],
        );
        assert_eq!(home, PathBuf::from("/home/user/.local/state"));
        let config = derive_base(
            Some(OsString::from("")),
            Some(OsString::from("/home/user")),
            ".config",
            &[".config"],
        );
        assert_eq!(config, PathBuf::from("/home/user/.config"));
        assert_eq!(
            recent_path().file_name().and_then(|name| name.to_str()),
            Some("reader-recent.conf")
        );
        assert_eq!(settings_path().file_name().and_then(|name| name.to_str()), Some("reader.conf"));
    }

    #[test]
    fn recent_round_trip_dedupes_and_survives_special_paths() {
        let dir = TempDir::new("recent");
        let first = dir.path.join("a book.pdf");
        let second = dir.path.join("notes.md");
        let odd = dir.path.join("weird=name\nfile.pdf");
        fs::write(&first, b"%PDF-1.4\n").expect("fixture");
        fs::write(&second, b"# notes\n").expect("fixture");

        let paths = vec![first.clone(), second.clone(), first.clone()];
        let serialized = serialize_recent(&paths);
        assert_eq!(parse_recent(&serialized), vec![first.clone(), second.clone()]);

        let odd_text = serialize_recent(std::slice::from_ref(&odd));
        assert_eq!(parse_recent(&odd_text), vec![odd]);

        let file = dir.path.join("state").join("reader-recent.conf");
        save_recent_to(&file, &paths).unwrap();
        assert_eq!(load_recent_from(&file), vec![first.clone(), second.clone()]);
        // A temporary file from the atomic save must never be left behind.
        let leftovers: Vec<_> = fs::read_dir(file.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn push_recent_dedupes_caps_and_loads_existing_files_only() {
        let dir = TempDir::new("push");
        let mut paths = Vec::new();
        for index in 0..15 {
            push_recent(&mut paths, Path::new(&format!("/tmp/book-{index}.pdf")));
        }
        assert_eq!(paths.len(), MAX_RECENT);
        assert_eq!(paths[0], PathBuf::from("/tmp/book-14.pdf"));
        push_recent(&mut paths, Path::new("/tmp/book-10.pdf"));
        assert_eq!(paths[0], PathBuf::from("/tmp/book-10.pdf"));
        assert_eq!(
            paths
                .iter()
                .filter(|path| path.ends_with("book-10.pdf"))
                .count(),
            1
        );

        let existing = dir.path.join("real.pdf");
        fs::write(&existing, b"%PDF").unwrap();
        let file = dir.path.join("recent.conf");
        save_recent_to(&file, &[existing.clone(), dir.path.join("missing.pdf")]).unwrap();
        assert_eq!(load_recent_from(&file), vec![existing]);
    }

    #[test]
    fn settings_round_trip_and_atomic_replace() {
        let dir = TempDir::new("settings");
        let file = dir.path.join("config").join("reader.conf");
        let settings = ReaderSettings {
            last_dir: Some(PathBuf::from("/home/user/My Documents")),
        };
        save_settings(&file, &settings).unwrap();
        assert_eq!(load_settings(&file), settings);

        let updated = ReaderSettings {
            last_dir: Some(PathBuf::from("/tmp/other")),
        };
        save_settings(&file, &updated).unwrap();
        assert_eq!(load_settings(&file), updated);
        assert_eq!(load_settings(&dir.path.join("absent.conf")), ReaderSettings::default());
    }

    #[test]
    fn zoom_steps_clamp_and_format() {
        assert_eq!(zoom_in(1.0), 1.25);
        assert_eq!(zoom_in(0.83), 0.9);
        assert_eq!(zoom_out(1.0), 0.9);
        assert_eq!(zoom_out(0.2), MIN_ZOOM);
        assert_eq!(zoom_in(8.0), MAX_ZOOM);
        assert_eq!(clamp_zoom(0.0), 1.0);
        assert_eq!(clamp_zoom(99.0), MAX_ZOOM);
        assert_eq!(format_zoom(1.0), "100%");
        assert_eq!(format_zoom(0.754), "75%");
        assert_eq!(render_dpi(1.0, 1), 96);
        assert_eq!(render_dpi(1.0, 2), 192);
        assert_eq!(render_dpi(2.0, 1), 192);
    }

    #[test]
    fn fit_math_accounts_for_rotation_and_viewport() {
        // On 595.28 x 841.89 pt (A4), 100% is 793.7 x 1122.5 CSS px.
        let width_px = pt_to_css_px(595.28);
        assert!((width_px - 793.706).abs() < 0.01);
        let width_zoom = fit_width_zoom(600.0, 595.28, 841.89, 0);
        assert!((width_zoom - 600.0 / width_px).abs() < 1e-6);
        let page_zoom = fit_page_zoom(600.0, 900.0, 595.28, 841.89, 0);
        assert!((page_zoom - (600.0 / width_px).min(900.0 / pt_to_css_px(841.89))).abs() < 1e-6);

        // Rotated 90°: page width and height swap.
        let (w, h) = rotated_dimensions(595.28, 841.89, 90);
        assert_eq!((w, h), (841.89, 595.28));
        let (css_w, css_h) = page_css_size(595.28, 841.89, 270, 1.0);
        assert!((css_w - pt_to_css_px(841.89)).abs() < 0.01);
        assert!((css_h - pt_to_css_px(595.28)).abs() < 0.01);
        assert_eq!(normalize_rotation(-90), 270);
        assert_eq!(rotate_clockwise(270), 0);
        assert_eq!(fit_width_zoom(0.0, 595.28, 841.89, 0), 1.0);
    }

    #[test]
    fn page_clamping_parsing_and_stepping() {
        assert_eq!(clamp_page(0, 5), 1);
        assert_eq!(clamp_page(9, 5), 5);
        assert_eq!(clamp_page(1, 0), 0);
        assert_eq!(parse_page_input("3", 10), Some(3));
        assert_eq!(parse_page_input(" 3 / 10 ", 10), Some(3));
        assert_eq!(parse_page_input("99", 10), Some(10));
        assert_eq!(parse_page_input("abc", 10), None);
        assert_eq!(parse_page_input("", 10), None);
        assert_eq!(parse_page_input("1", 0), None);
        assert_eq!(next_page(3, 5), 4);
        assert_eq!(next_page(5, 5), 5);
        assert_eq!(previous_page(1, 5), 1);
        assert_eq!(previous_page(3, 5), 2);
    }
}
