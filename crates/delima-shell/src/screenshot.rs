//! Screenshot capture: RGBA loading, region cropping, PNG saving, clipboard
//! copy, and the interactive region-selection overlay.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gtk::prelude::*;
use gtk::{Align, Box as GtkBox, Button, DrawingArea, Label, Orientation, Overlay, Picture};

/// Smallest selectable region edge, in source pixels.
pub const MIN_REGION_SIZE: i32 = 8;

/// What the region overlay resolved to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CaptureChoice {
    /// Capture the whole frozen frame.
    Full,
    /// Capture `(x, y, width, height)` in source pixels.
    Region((i32, i32, i32, i32)),
}

/// One captured frame: the original top-down RGBA8 pixels plus the texture
/// built from them. Keeping the pixels is what lets a region selection crop in
/// pure Rust before constructing the final texture.
pub struct CapturedScreenshot {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
    pub texture: gtk::gdk::Texture,
}

impl CapturedScreenshot {
    /// Builds a capture from an already-loaded RGBA buffer.
    #[must_use]
    pub fn from_rgba(width: u32, height: u32, pixels: Vec<u8>) -> Result<Self, String> {
        if width == 0 || height == 0 {
            return Err("The screenshot capture has zero dimensions.".to_string());
        }
        let expected = (width as usize)
            .checked_mul(4)
            .and_then(|stride| stride.checked_mul(height as usize))
            .ok_or_else(|| "Screenshot dimensions overflow the pixel buffer.".to_string())?;
        if pixels.len() < expected {
            return Err(format!(
                "The screenshot capture is truncated ({} of {expected} bytes).",
                pixels.len()
            ));
        }
        let texture = texture_from_rgba(pixels.clone(), width, height)?;
        Ok(Self {
            width,
            height,
            pixels,
            texture,
        })
    }

    /// Reads a compositor RGBA capture and removes the temporary file.
    pub fn load(path: &Path, width: u32, height: u32) -> Result<Self, String> {
        let result = Self::load_inner(path, width, height);
        if let Err(error) = &result {
            eprintln!(
                "delima-shell: could not load screenshot capture {}: {error}",
                path.display()
            );
        }
        result
    }

    fn load_inner(path: &Path, width: u32, height: u32) -> Result<Self, String> {
        let read = std::fs::read(path);
        let _ = std::fs::remove_file(path);
        let bytes =
            read.map_err(|error| format!("Could not read the screenshot capture: {error}"))?;

        if width == 0 || height == 0 {
            return Err("The screenshot capture has zero dimensions.".to_string());
        }
        let stride = (width as usize)
            .checked_mul(4)
            .ok_or_else(|| "Screenshot dimensions overflow the row stride.".to_string())?;
        let expected = stride
            .checked_mul(height as usize)
            .ok_or_else(|| "Screenshot dimensions overflow the pixel buffer.".to_string())?;
        if bytes.len() < expected {
            return Err(format!(
                "The screenshot capture is truncated ({} of {expected} bytes).",
                bytes.len()
            ));
        }
        let mut pixels = bytes;
        if pixels.len() > expected {
            pixels.truncate(expected);
        }
        let texture = texture_from_rgba(pixels.clone(), width, height)?;
        Ok(Self {
            width,
            height,
            pixels,
            texture,
        })
    }

    /// Crops `rect` out of the original pixels and builds its texture.
    pub fn cropped_texture(
        &self,
        rect: (i32, i32, i32, i32),
    ) -> Result<(gtk::gdk::Texture, u32, u32), String> {
        let Some((x, y, width, height)) = clamp_rect(rect, self.width, self.height) else {
            return Err("The selected region is empty or out of bounds.".to_string());
        };
        let pixels = crop_rgba(&self.pixels, self.width, self.height, (x, y, width, height));
        if pixels.is_empty() {
            return Err("The selected region could not be cropped.".to_string());
        }
        let width = width as u32;
        let height = height as u32;
        let texture = texture_from_rgba(pixels, width, height)?;
        Ok((texture, width, height))
    }
}

/// Clamps `(x, y, w, h)` to the source image, returning `None` when the
/// intersection is empty.
#[must_use]
pub fn clamp_rect(
    rect: (i32, i32, i32, i32),
    src_w: u32,
    src_h: u32,
) -> Option<(i32, i32, i32, i32)> {
    if src_w == 0 || src_h == 0 {
        return None;
    }
    let (x, y, w, h) = rect;
    if w <= 0 || h <= 0 {
        return None;
    }
    let sw = i64::from(src_w);
    let sh = i64::from(src_h);
    let x0 = i64::from(x).clamp(0, sw);
    let y0 = i64::from(y).clamp(0, sh);
    let x1 = (i64::from(x) + i64::from(w)).clamp(0, sw);
    let y1 = (i64::from(y) + i64::from(h)).clamp(0, sh);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let width = i32::try_from(x1 - x0).ok()?;
    let height = i32::try_from(y1 - y0).ok()?;
    let x = i32::try_from(x0).ok()?;
    let y = i32::try_from(y0).ok()?;
    Some((x, y, width, height))
}

/// Crops a sub-rectangle out of a top-down RGBA8 buffer.
///
/// Returns an empty vector when the source is too small or the rectangle does
/// not intersect it. Rectangles that extend past an edge are clamped.
#[must_use]
pub fn crop_rgba(pixels: &[u8], src_w: u32, src_h: u32, rect: (i32, i32, i32, i32)) -> Vec<u8> {
    let Some((x, y, width, height)) = clamp_rect(rect, src_w, src_h) else {
        return Vec::new();
    };
    let Some(stride) = (src_w as usize).checked_mul(4) else {
        return Vec::new();
    };
    let Some(expected) = stride.checked_mul(src_h as usize) else {
        return Vec::new();
    };
    if pixels.len() < expected {
        return Vec::new();
    }
    let row_bytes = match (width as usize).checked_mul(4) {
        Some(bytes) => bytes,
        None => return Vec::new(),
    };
    let Some(out_len) = row_bytes.checked_mul(height as usize) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(out_len);
    for row in 0..height as usize {
        let src_y = y as usize + row;
        let src_x = x as usize * 4;
        let start = match src_y
            .checked_mul(stride)
            .and_then(|base| base.checked_add(src_x))
        {
            Some(start) => start,
            None => return Vec::new(),
        };
        let Some(end) = start.checked_add(row_bytes) else {
            return Vec::new();
        };
        if end > pixels.len() {
            return Vec::new();
        }
        out.extend_from_slice(&pixels[start..end]);
    }
    out
}

/// Builds a `MemoryTexture` from top-down RGBA8 pixels.
pub fn texture_from_rgba(
    pixels: Vec<u8>,
    width: u32,
    height: u32,
) -> Result<gtk::gdk::Texture, String> {
    if width == 0 || height == 0 {
        return Err("Screenshot dimensions are zero.".to_string());
    }
    let width_i32 =
        i32::try_from(width).map_err(|_| "Screenshot width is too large for GTK.".to_string())?;
    let height_i32 =
        i32::try_from(height).map_err(|_| "Screenshot height is too large for GTK.".to_string())?;
    let stride = (width as usize)
        .checked_mul(4)
        .ok_or_else(|| "Screenshot row stride overflows.".to_string())?;
    let expected = stride
        .checked_mul(height as usize)
        .ok_or_else(|| "Screenshot pixel buffer overflows.".to_string())?;
    if pixels.len() < expected {
        return Err("Screenshot pixel buffer is incomplete.".to_string());
    }
    let bytes = gtk::glib::Bytes::from_owned(pixels);
    let texture: gtk::gdk::Texture = gtk::gdk::MemoryTexture::new(
        width_i32,
        height_i32,
        gtk::gdk::MemoryFormat::R8g8b8a8,
        &bytes,
        stride,
    )
    .upcast();
    Ok(texture)
}

/// Formats `Screenshot_YYYY-MM-DD_HH-MM-SS.png`.
#[must_use]
pub fn screenshot_filename(
    year: i32,
    month: i32,
    day: i32,
    hour: i32,
    minute: i32,
    second: i32,
) -> String {
    format!("Screenshot_{year:04}-{month:02}-{day:02}_{hour:02}-{minute:02}-{second:02}.png")
}

/// Formats the current local time as the screenshot filename.
#[must_use]
pub fn screenshot_filename_now() -> String {
    if let Ok(now) = gtk::glib::DateTime::now_local() {
        return screenshot_filename(
            now.year(),
            now.month(),
            now.day_of_month(),
            now.hour(),
            now.minute(),
            now.second(),
        );
    }
    if let Ok(now) = gtk::glib::DateTime::now_utc() {
        return screenshot_filename(
            now.year(),
            now.month(),
            now.day_of_month(),
            now.hour(),
            now.minute(),
            now.second(),
        );
    }
    "Screenshot.png".to_string()
}

/// Resolves `<Pictures>/Screenshots`, falling back to `$HOME/Pictures`.
#[must_use]
pub fn screenshot_dir_from(pictures: Option<PathBuf>, home: Option<PathBuf>) -> PathBuf {
    let base = pictures
        .filter(|path| !path.as_os_str().is_empty())
        .or_else(|| {
            home.filter(|path| !path.as_os_str().is_empty())
                .map(|path| path.join("Pictures"))
        })
        .unwrap_or_else(|| PathBuf::from("Pictures"));
    base.join("Screenshots")
}

/// Resolves the default screenshot directory on this system.
#[must_use]
pub fn screenshot_dir() -> PathBuf {
    let chosen = PathBuf::from(delima_ipc::prefs::get("screenshots", ""));
    if chosen.is_absolute() && chosen.is_dir() {
        return chosen;
    }
    let pictures = gtk::glib::user_special_dir(gtk::glib::UserDirectory::Pictures);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    screenshot_dir_from(pictures, home)
}

/// Writes `texture` as a timestamped PNG under `dir`.
pub fn save_texture_to_dir(texture: &gtk::gdk::Texture, dir: &Path) -> Result<PathBuf, String> {
    if let Err(error) = std::fs::create_dir_all(dir) {
        let message = format!("Could not create {}: {error}", dir.display());
        eprintln!("delima-shell: screenshot save failed: {message}");
        return Err(message);
    }
    let path = dir.join(screenshot_filename_now());
    if let Err(error) = texture.save_to_png(&path) {
        let message = format!("Could not save {}: {error}", path.display());
        eprintln!("delima-shell: screenshot save failed: {message}");
        return Err(message);
    }
    Ok(path)
}

/// Writes `texture` as a timestamped PNG under [`screenshot_dir`].
pub fn save_texture(texture: &gtk::gdk::Texture) -> Result<PathBuf, String> {
    save_texture_to_dir(texture, &screenshot_dir())
}

/// Puts `texture` on the default clipboard so `Ctrl+V` pastes the image.
pub fn copy_texture(texture: &gtk::gdk::Texture) {
    let Some(display) = gtk::gdk::Display::default() else {
        eprintln!("delima-shell: could not copy screenshot: no default GDK display");
        return;
    };
    display.clipboard().set_texture(texture);
}

/// Chooses the no-bus fallback for revealing `path`.
#[must_use]
fn fallback_open_plan(
    path: &str,
    has_delima_files: bool,
) -> delima_system::notifications::FileOpen {
    crate::backends::notify_dbus::file_open_plan(path, false, has_delima_files)
}

/// Opens `path` in `delima-files` / the configured file manager without
/// blocking the GTK main loop.
pub fn open_folder(path: &Path) {
    let path_text = path.to_string_lossy().into_owned();
    gtk::gio::bus_get(
        gtk::gio::BusType::Session,
        gtk::gio::Cancellable::NONE,
        move |result| match result {
            Ok(connection) => {
                crate::backends::notify_dbus::open_in_file_manager(&connection, &path_text);
            }
            Err(error) => {
                eprintln!("delima-shell: session bus unavailable to open {path_text}: {error}");
                let has_delima_files = delima_system::tool_available("delima-files");
                match fallback_open_plan(&path_text, has_delima_files) {
                    delima_system::notifications::FileOpen::Run(command) => {
                        crate::backends::notify_dbus::launch_open_command(command, &path_text);
                    }
                    delima_system::notifications::FileOpen::ShowItems(_) => {
                        let fallback =
                            crate::backends::notify_dbus::parent_open_command(&path_text);
                        eprintln!(
                            "delima-shell: ShowItems unavailable without a bus; falling back to {}",
                            fallback.display()
                        );
                        crate::backends::notify_dbus::launch_open_command(fallback, &path_text);
                    }
                }
            }
        },
    );
}

/// Opens `path` with the desktop's default handler without blocking.
pub fn play_file(path: &Path) {
    let mut command = std::process::Command::new("xdg-open");
    command.arg(path);
    crate::layer_preload::sanitize_std_command(&mut command);
    if let Err(error) = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        eprintln!("delima-shell: could not play {}: {error}", path.display());
    }
}

/// Whether a source-pixel rectangle is large enough to capture.
#[must_use]
pub fn region_meets_min(rect: (i32, i32, i32, i32)) -> bool {
    rect.2 >= MIN_REGION_SIZE && rect.3 >= MIN_REGION_SIZE
}

/// Maps a widget-space rectangle to source pixels, clamped to the image.
#[must_use]
pub fn widget_rect_to_source(
    rect: (f64, f64, f64, f64),
    widget_w: f64,
    widget_h: f64,
    src_w: u32,
    src_h: u32,
) -> Option<(i32, i32, i32, i32)> {
    if !widget_w.is_finite()
        || !widget_h.is_finite()
        || widget_w <= 0.0
        || widget_h <= 0.0
        || src_w == 0
        || src_h == 0
    {
        return None;
    }
    let (x, y, w, h) = rect;
    if !x.is_finite() || !y.is_finite() || !w.is_finite() || !h.is_finite() || w <= 0.0 || h <= 0.0
    {
        return None;
    }
    let scale_x = f64::from(src_w) / widget_w;
    let scale_y = f64::from(src_h) / widget_h;
    let x0 = (x * scale_x).floor().clamp(0.0, f64::from(src_w));
    let y0 = (y * scale_y).floor().clamp(0.0, f64::from(src_h));
    let x1 = ((x + w) * scale_x).ceil().clamp(0.0, f64::from(src_w));
    let y1 = ((y + h) * scale_y).ceil().clamp(0.0, f64::from(src_h));
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let width = i32::try_from((x1 - x0) as u64).ok()?;
    let height = i32::try_from((y1 - y0) as u64).ok()?;
    Some((x0 as i32, y0 as i32, width, height))
}

/// Keeps a drag rectangle inside the widget and orders its corners.
fn normalize_widget_rect(
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    width: f64,
    height: f64,
) -> Option<(f64, f64, f64, f64)> {
    if width <= 0.0 || height <= 0.0 {
        return None;
    }
    let ax = x0.clamp(0.0, width);
    let bx = x1.clamp(0.0, width);
    let ay = y0.clamp(0.0, height);
    let by = y1.clamp(0.0, height);
    let (left, right) = if ax <= bx { (ax, bx) } else { (bx, ax) };
    let (top, bottom) = if ay <= by { (ay, by) } else { (by, ay) };
    let w = right - left;
    let h = bottom - top;
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    Some((left, top, w, h))
}

/// Interactive fullscreen region picker over a frozen capture.
pub struct ScreenshotOverlay {
    root: Overlay,
    area: DrawingArea,
    size_pill: Label,
    capture_button: Button,
    full_button: Button,
    cancel_button: Button,
    width: u32,
    height: u32,
    selection: Rc<Cell<Option<(f64, f64, f64, f64)>>>,
    drag_start: Cell<Option<(f64, f64)>>,
    on_capture: Rc<dyn Fn(CaptureChoice)>,
    on_cancel: Rc<dyn Fn()>,
    completed: Cell<bool>,
}

/// Shared name for the region picker used by recording flows.
pub type CaptureOverlay = ScreenshotOverlay;

impl ScreenshotOverlay {
    /// Builds the overlay for a frozen `texture`.
    pub fn new(
        texture: &gtk::gdk::Texture,
        width: u32,
        height: u32,
        on_capture: impl Fn(CaptureChoice) + 'static,
        on_cancel: impl Fn() + 'static,
    ) -> Rc<Self> {
        let root = Overlay::new();
        root.add_css_class("tupai-screenshot-overlay");
        root.set_hexpand(true);
        root.set_vexpand(true);
        root.set_can_target(true);
        root.set_focusable(true);

        let picture = Picture::for_paintable(texture);
        picture.set_content_fit(gtk::ContentFit::Fill);
        picture.set_hexpand(true);
        picture.set_vexpand(true);
        picture.set_can_target(false);
        root.set_child(Some(&picture));

        let area = DrawingArea::new();
        area.add_css_class("tupai-screenshot-area");
        area.set_hexpand(true);
        area.set_vexpand(true);
        area.set_can_target(true);

        let selection: Rc<Cell<Option<(f64, f64, f64, f64)>>> = Rc::new(Cell::new(None));
        {
            let selection = selection.clone();
            area.set_draw_func(move |area, cr, width, height| {
                draw_selection(area, cr, width, height, selection.get());
            });
        }
        root.add_overlay(&area);

        let size_pill = Label::new(None);
        size_pill.add_css_class("tupai-screenshot-size-pill");
        size_pill.set_halign(Align::Start);
        size_pill.set_valign(Align::Start);
        size_pill.set_visible(false);
        size_pill.set_can_target(false);
        root.add_overlay(&size_pill);

        let actions = GtkBox::new(Orientation::Horizontal, 6);
        actions.add_css_class("tupai-screenshot-actions");
        actions.set_halign(Align::Center);
        actions.set_valign(Align::End);
        actions.set_margin_bottom(28);

        let capture_button = Button::with_label("Copy & Save");
        capture_button.add_css_class("tupai-screenshot-primary");
        capture_button.set_tooltip_text(Some("Copy and save the selected region (Enter)"));
        capture_button.set_sensitive(false);
        let full_button = Button::with_label("Full Screen");
        full_button.set_tooltip_text(Some("Capture the whole screen"));
        let cancel_button = Button::with_label("Cancel");
        cancel_button.set_tooltip_text(Some("Cancel (Esc)"));
        actions.append(&capture_button);
        actions.append(&full_button);
        actions.append(&cancel_button);
        root.add_overlay(&actions);

        let overlay = Rc::new(Self {
            root,
            area,
            size_pill,
            capture_button,
            full_button,
            cancel_button,
            width,
            height,
            selection,
            drag_start: Cell::new(None),
            on_capture: Rc::new(on_capture),
            on_cancel: Rc::new(on_cancel),
            completed: Cell::new(false),
        });
        overlay.attach_controllers();
        overlay
    }

    /// The widget mounted in the preview root or native layer window.
    #[must_use]
    pub fn widget(&self) -> &Overlay {
        &self.root
    }

    fn attach_controllers(self: &Rc<Self>) {
        {
            let weak = Rc::downgrade(self);
            self.capture_button.connect_clicked(move |_| {
                if let Some(overlay) = weak.upgrade() {
                    let _ = overlay.complete_current();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.full_button.connect_clicked(move |_| {
                if let Some(overlay) = weak.upgrade() {
                    overlay.emit(CaptureChoice::Full);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.cancel_button.connect_clicked(move |_| {
                if let Some(overlay) = weak.upgrade() {
                    overlay.cancel();
                }
            });
        }

        let drag = gtk::GestureDrag::new();
        drag.set_button(gtk::gdk::BUTTON_PRIMARY);
        {
            let weak = Rc::downgrade(self);
            drag.connect_drag_begin(move |_, x, y| {
                if let Some(overlay) = weak.upgrade() {
                    overlay.drag_start.set(Some((x, y)));
                    overlay.selection.set(None);
                    overlay.size_pill.set_visible(false);
                    overlay.capture_button.set_sensitive(false);
                    overlay.area.queue_draw();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            drag.connect_drag_update(move |_, dx, dy| {
                let Some(overlay) = weak.upgrade() else {
                    return;
                };
                let Some((sx, sy)) = overlay.drag_start.get() else {
                    return;
                };
                let width = f64::from(overlay.area.width());
                let height = f64::from(overlay.area.height());
                let rect = normalize_widget_rect(sx, sy, sx + dx, sy + dy, width, height);
                overlay.selection.set(rect);
                overlay.update_selection_ui();
                overlay.area.queue_draw();
            });
        }
        {
            let weak = Rc::downgrade(self);
            drag.connect_drag_end(move |_, _, _| {
                let Some(overlay) = weak.upgrade() else {
                    return;
                };
                overlay.drag_start.set(None);
                if let Some(rect) = overlay.source_rect()
                    && region_meets_min(rect)
                {
                    overlay.emit(CaptureChoice::Region(rect));
                    return;
                }
                overlay.selection.set(None);
                overlay.size_pill.set_visible(false);
                overlay.capture_button.set_sensitive(false);
                overlay.area.queue_draw();
            });
        }
        self.area.add_controller(drag);

        let right_click = gtk::GestureClick::new();
        right_click.set_button(gtk::gdk::BUTTON_SECONDARY);
        {
            let weak = Rc::downgrade(self);
            right_click.connect_pressed(move |_, _, _, _| {
                if let Some(overlay) = weak.upgrade() {
                    overlay.cancel();
                }
            });
        }
        self.root.add_controller(right_click);
    }

    /// The current selection in source pixels, if any.
    #[must_use]
    pub fn source_rect(&self) -> Option<(i32, i32, i32, i32)> {
        let rect = self.selection.get()?;
        widget_rect_to_source(
            rect,
            f64::from(self.area.width()),
            f64::from(self.area.height()),
            self.width,
            self.height,
        )
    }

    /// Captures the current selection when it meets the minimum size.
    pub fn complete_current(&self) -> bool {
        if let Some(rect) = self.source_rect()
            && region_meets_min(rect)
        {
            self.emit(CaptureChoice::Region(rect));
            return true;
        }
        false
    }

    /// Cancels the overlay.
    pub fn cancel(&self) {
        if self.completed.replace(true) {
            return;
        }
        (self.on_cancel)();
    }

    fn emit(&self, choice: CaptureChoice) {
        if self.completed.replace(true) {
            return;
        }
        (self.on_capture)(choice);
    }

    fn update_selection_ui(&self) {
        let Some(rect) = self.selection.get() else {
            self.size_pill.set_visible(false);
            self.capture_button.set_sensitive(false);
            return;
        };
        let area_w = f64::from(self.area.width());
        let area_h = f64::from(self.area.height());
        let Some(source) = widget_rect_to_source(rect, area_w, area_h, self.width, self.height)
        else {
            self.size_pill.set_visible(false);
            self.capture_button.set_sensitive(false);
            return;
        };
        self.size_pill
            .set_label(&format!("{} × {}", source.2, source.3));
        self.size_pill.set_visible(true);
        let max_x = (area_w - 112.0).max(8.0);
        let x = rect.0.clamp(8.0, max_x);
        let y = if rect.1 >= 46.0 {
            rect.1 - 38.0
        } else {
            (rect.1 + rect.3 + 8.0).min((area_h - 34.0).max(8.0))
        };
        self.size_pill.set_margin_start(x.round() as i32);
        self.size_pill.set_margin_top(y.round() as i32);
        self.capture_button.set_sensitive(region_meets_min(source));
    }
}

fn draw_selection(
    area: &DrawingArea,
    cr: &gtk::cairo::Context,
    width: i32,
    height: i32,
    selection: Option<(f64, f64, f64, f64)>,
) {
    let width = f64::from(width);
    let height = f64::from(height);
    if width <= 0.0 || height <= 0.0 {
        return;
    }
    let accent = area.color();
    let (ar, ag, ab, aa) = (
        f64::from(accent.red()),
        f64::from(accent.green()),
        f64::from(accent.blue()),
        f64::from(accent.alpha()),
    );

    match selection {
        Some((x, y, w, h)) if w > 0.0 && h > 0.0 => {
            let left = x.clamp(0.0, width);
            let top = y.clamp(0.0, height);
            let right = (x + w).clamp(0.0, width);
            let bottom = (y + h).clamp(0.0, height);
            let sw = (right - left).max(0.0);
            let sh = (bottom - top).max(0.0);

            cr.set_source_rgba(0.0, 0.0, 0.0, 0.34);
            for (rx, ry, rw, rh) in [
                (0.0, 0.0, width, top),
                (0.0, bottom, width, (height - bottom).max(0.0)),
                (0.0, top, left, sh),
                (right, top, (width - right).max(0.0), sh),
            ] {
                if rw > 0.0 && rh > 0.0 {
                    cr.rectangle(rx, ry, rw, rh);
                    let _ = cr.fill();
                }
            }

            cr.set_source_rgba(ar, ag, ab, aa);
            cr.set_line_width(2.0);
            cr.rectangle(
                left + 1.0,
                top + 1.0,
                (sw - 2.0).max(0.0),
                (sh - 2.0).max(0.0),
            );
            let _ = cr.stroke();
            for (hx, hy) in [(left, top), (right, top), (left, bottom), (right, bottom)] {
                cr.rectangle(hx - 3.0, hy - 3.0, 6.0, 6.0);
                let _ = cr.fill();
            }
        }
        _ => {
            cr.set_source_rgba(0.0, 0.0, 0.0, 0.28);
            cr.rectangle(0.0, 0.0, width, height);
            let _ = cr.fill();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rgba_pixel(value: u8) -> [u8; 4] {
        [value, value.wrapping_add(1), value.wrapping_add(2), 255]
    }

    fn buffer(width: u32, height: u32) -> Vec<u8> {
        let mut out = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                let value = (y * width + x) as u8;
                out.extend_from_slice(&rgba_pixel(value));
            }
        }
        out
    }

    #[test]
    fn crop_rgba_extracts_a_valid_sub_rectangle() {
        let pixels = buffer(4, 3);
        let cropped = crop_rgba(&pixels, 4, 3, (1, 1, 2, 2));
        let mut expected = Vec::new();
        for y in 1..3 {
            for x in 1..3 {
                expected.extend_from_slice(&rgba_pixel(y * 4 + x));
            }
        }
        assert_eq!(cropped, expected);
        assert_eq!(cropped.len(), 2 * 2 * 4);
    }

    #[test]
    fn crop_rgba_clamps_rectangles_that_cross_an_edge() {
        let pixels = buffer(3, 2);
        let cropped = crop_rgba(&pixels, 3, 2, (2, 1, 10, 10));
        assert_eq!(cropped, rgba_pixel(5).to_vec());
    }

    #[test]
    fn crop_rgba_guards_zero_and_out_of_bounds_requests() {
        let pixels = buffer(2, 2);
        assert!(crop_rgba(&pixels, 2, 2, (0, 0, 0, 2)).is_empty());
        assert!(crop_rgba(&pixels, 2, 2, (0, 0, 2, 0)).is_empty());
        assert!(crop_rgba(&pixels, 2, 2, (-5, -5, 2, 2)).is_empty());
        assert!(crop_rgba(&pixels, 2, 2, (2, 0, 1, 1)).is_empty());
        assert!(crop_rgba(&pixels, 2, 2, (0, 2, 1, 1)).is_empty());
        assert!(crop_rgba(&pixels, 0, 2, (0, 0, 1, 1)).is_empty());
        assert!(crop_rgba(&[], 2, 2, (0, 0, 1, 1)).is_empty());
        assert!(crop_rgba(&pixels[..4], 2, 2, (0, 0, 1, 1)).is_empty());
    }

    #[test]
    fn screenshot_filename_uses_the_stable_timestamp_format() {
        assert_eq!(
            screenshot_filename(2026, 12, 15, 9, 5, 7),
            "Screenshot_2026-12-15_09-05-07.png"
        );
        assert_eq!(
            screenshot_filename(2024, 1, 2, 23, 59, 0),
            "Screenshot_2024-01-02_23-59-00.png"
        );
    }

    #[test]
    fn screenshot_directory_prefers_the_pictures_dir_and_falls_back_to_home() {
        let pictures = PathBuf::from("/data/Pictures");
        let home = PathBuf::from("/home/tester");
        assert_eq!(
            screenshot_dir_from(Some(pictures.clone()), Some(home.clone())),
            pictures.join("Screenshots")
        );
        assert_eq!(
            screenshot_dir_from(None, Some(home.clone())),
            home.join("Pictures").join("Screenshots")
        );
        assert_eq!(
            screenshot_dir_from(Some(PathBuf::new()), Some(home)),
            PathBuf::from("/home/tester/Pictures/Screenshots")
        );
        assert_eq!(
            screenshot_dir_from(None, None),
            PathBuf::from("Pictures/Screenshots")
        );
    }

    #[gtk::test]
    fn screenshot_save_and_load_round_trip_in_a_temp_directory() {
        let _gtk = crate::gtk_test_lock::lock();
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let raw_dir = std::env::temp_dir().join(format!(
            "delima-shell-screenshot-raw-{}-{unique}",
            std::process::id()
        ));
        let out_dir = std::env::temp_dir().join(format!(
            "delima-shell-screenshot-out-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&raw_dir).expect("create raw capture dir");
        let raw_path = raw_dir.join("capture.rgba");
        let pixels: Vec<u8> = vec![
            255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
        ];
        std::fs::write(&raw_path, &pixels).expect("write raw capture");

        let capture = CapturedScreenshot::load(&raw_path, 2, 2).expect("load capture");
        assert!(!raw_path.exists(), "load removes the temporary capture");

        let saved = save_texture_to_dir(&capture.texture, &out_dir).expect("save PNG");
        assert_eq!(saved.parent(), Some(out_dir.as_path()));
        assert_eq!(saved.extension().and_then(|ext| ext.to_str()), Some("png"));
        let bytes = std::fs::read(&saved).expect("read saved PNG");
        assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));

        let pixbuf = gtk::gdk::gdk_pixbuf::Pixbuf::from_file(&saved).expect("decode saved PNG");
        assert_eq!((pixbuf.width(), pixbuf.height()), (2, 2));

        let _ = std::fs::remove_dir_all(&raw_dir);
        let _ = std::fs::remove_dir_all(&out_dir);
    }

    #[test]
    fn fallback_open_plan_selects_the_saved_png_and_parent_directory() {
        use std::ffi::OsString;

        let saved = "/home/user/Pictures/Screenshots/Screenshot_2026-12-15_09-05-07.png";
        match fallback_open_plan(saved, true) {
            delima_system::notifications::FileOpen::Run(command) => {
                assert_eq!(command.program, "delima-files");
                assert_eq!(
                    command.args,
                    vec![OsString::from("--select"), OsString::from(saved)],
                    "the saved PNG itself must be highlighted, not just its folder"
                );
            }
            other => panic!("expected delima-files fallback, got {other:?}"),
        }

        match fallback_open_plan(saved, false) {
            delima_system::notifications::FileOpen::Run(command) => {
                assert_eq!(command.program, "xdg-open");
                assert_eq!(
                    command.args,
                    vec![OsString::from("/home/user/Pictures/Screenshots")]
                );
            }
            other => panic!("expected xdg-open parent fallback, got {other:?}"),
        }
    }

    #[test]
    fn failed_primary_launcher_falls_back_to_xdg_open_parent_directory() {
        use std::ffi::OsString;

        let saved = "/home/user/Pictures/Screenshots/Screenshot_2026-12-15_09-05-07.png";
        let primary = match fallback_open_plan(saved, true) {
            delima_system::notifications::FileOpen::Run(command) => command,
            other => panic!("expected delima-files primary plan, got {other:?}"),
        };
        let fallback = crate::backends::notify_dbus::failed_launch_fallback(saved, &primary)
            .expect("a failed delima-files launch must fall back");

        assert_eq!(fallback.program, "xdg-open");
        assert_eq!(
            fallback.args,
            vec![OsString::from("/home/user/Pictures/Screenshots")],
            "fallback must open the screenshot's parent directory"
        );
        assert!(
            crate::backends::notify_dbus::failed_launch_fallback(saved, &fallback).is_none(),
            "xdg-open has no further fallback"
        );
    }

    #[test]
    fn widget_rects_map_to_source_pixels_and_require_the_minimum() {
        assert_eq!(
            widget_rect_to_source((10.0, 20.0, 100.0, 50.0), 200.0, 100.0, 400, 200),
            Some((20, 40, 200, 100))
        );
        assert!(widget_rect_to_source((0.0, 0.0, 4.0, 4.0), 200.0, 100.0, 400, 200).is_some());
        let small = widget_rect_to_source((0.0, 0.0, 3.0, 3.0), 100.0, 100.0, 100, 100).unwrap();
        assert!(!region_meets_min(small));
        assert!(widget_rect_to_source((0.0, 0.0, 10.0, 10.0), 0.0, 100.0, 100, 100).is_none());
    }
}
