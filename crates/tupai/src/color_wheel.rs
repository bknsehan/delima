//! A Tupai-native HSV color wheel: hue ring plus saturation/value square.
//!
//! Deliberately not `GtkColorDialog`: the picker lives in the same Tupai
//! dialog chrome as the rest of the desktop, draws with Cairo at any scale, and
//! exposes pure HSV geometry so the hit testing is unit-tested without a
//! display.

use std::cell::{Cell, RefCell};
use std::f64::consts::TAU;
use std::rc::Rc;

use gtk::cairo;
use gtk::prelude::*;
use gtk::{Align, Box as GtkBox, Button, DrawingArea, Entry, Label, Orientation, Window};

use crate::dialog::TupaiDialog;
use crate::style;
use crate::theme::AccentColor;

/// Number of hue segments painted around the ring.
const HUE_STEPS: usize = 180;
/// Side of the wheel drawing area, in logical pixels.
const WHEEL_SIZE: i32 = 260;

/// Which control a pointer press landed on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WheelPart {
    /// The outer hue ring.
    Ring,
    /// The inner saturation/value square.
    Square,
}

/// Drawing and hit-testing geometry for one wheel size.
#[derive(Clone, Copy, Debug)]
struct WheelGeometry {
    cx: f64,
    cy: f64,
    /// Outer radius of the hue ring.
    outer: f64,
    ring_width: f64,
    /// Centre line of the hue ring.
    ring_mid: f64,
    /// Side of the inscribed square.
    side: f64,
    x0: f64,
    y0: f64,
}

impl WheelGeometry {
    fn new(width: f64, height: f64) -> Self {
        let cx = width / 2.0;
        let cy = height / 2.0;
        let outer = (width.min(height) / 2.0 - 2.0).max(1.0);
        let ring_width = (outer * 0.22).clamp(8.0, outer * 0.5);
        let ring_mid = outer - ring_width / 2.0;
        let inner = (outer - ring_width - 6.0).max(1.0);
        let half = inner / std::f64::consts::SQRT_2;
        Self {
            cx,
            cy,
            outer,
            ring_width,
            ring_mid,
            side: half * 2.0,
            x0: cx - half,
            y0: cy - half,
        }
    }

    /// Which part of the wheel contains `(x, y)`.
    fn part_at(&self, x: f64, y: f64) -> Option<WheelPart> {
        if x >= self.x0 && x <= self.x0 + self.side && y >= self.y0 && y <= self.y0 + self.side {
            return Some(WheelPart::Square);
        }
        let dx = x - self.cx;
        let dy = y - self.cy;
        if (dx * dx + dy * dy).sqrt() <= self.outer {
            Some(WheelPart::Ring)
        } else {
            None
        }
    }

    /// Hue in degrees for a point on the ring.
    fn hue_at(&self, x: f64, y: f64) -> f64 {
        (y - self.cy)
            .atan2(x - self.cx)
            .to_degrees()
            .rem_euclid(360.0)
    }

    /// Saturation and value for a point in the square.
    fn saturation_value_at(&self, x: f64, y: f64) -> (f64, f64) {
        let saturation = ((x - self.x0) / self.side).clamp(0.0, 1.0);
        let value = 1.0 - ((y - self.y0) / self.side).clamp(0.0, 1.0);
        (saturation, value)
    }

    /// Screen position of a hue marker.
    fn hue_point(&self, hue: f64) -> (f64, f64) {
        let angle = hue.to_radians();
        (
            self.cx + self.ring_mid * angle.cos(),
            self.cy + self.ring_mid * angle.sin(),
        )
    }

    /// Screen position of a saturation/value marker.
    fn sv_point(&self, saturation: f64, value: f64) -> (f64, f64) {
        (
            self.x0 + saturation.clamp(0.0, 1.0) * self.side,
            self.y0 + (1.0 - value.clamp(0.0, 1.0)) * self.side,
        )
    }
}

/// HSV state shared by the accent wheel and the RGBA drawing color picker.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Hsv {
    pub(crate) hue: f64,
    pub(crate) saturation: f64,
    pub(crate) value: f64,
}

impl Hsv {
    pub(crate) fn from_color(color: AccentColor) -> Self {
        let (hue, saturation, value) = color.to_hsv();
        Self {
            hue,
            saturation,
            value,
        }
    }

    pub(crate) fn color(self) -> AccentColor {
        AccentColor::from_hsv(self.hue, self.saturation, self.value)
    }
}

struct WheelState {
    hsv: Hsv,
    watchers: Vec<Rc<dyn Fn(Hsv)>>,
}

/// Reusable wheel widget behind `TupaiColorWheel` and `TupaiColorPicker`.
#[derive(Clone)]
pub(crate) struct WheelCore {
    area: DrawingArea,
    state: Rc<RefCell<WheelState>>,
}

impl WheelCore {
    pub(crate) fn new(initial: Hsv, size: i32) -> Self {
        let state = Rc::new(RefCell::new(WheelState {
            hsv: initial,
            watchers: Vec::new(),
        }));

        let area = DrawingArea::new();
        area.set_content_width(size);
        area.set_content_height(size);
        area.set_halign(Align::Center);
        area.set_valign(Align::Center);
        area.update_property(&[gtk::accessible::Property::Label("Color wheel")]);
        area.set_cursor_from_name(Some("crosshair"));
        {
            let state = Rc::clone(&state);
            area.set_draw_func(move |_, cr, width, height| {
                let hsv = state.borrow().hsv;
                paint(cr, f64::from(width), f64::from(height), hsv);
            });
        }

        let drag = gtk::GestureDrag::new();
        let start: Rc<Cell<Option<(f64, f64, WheelPart)>>> = Rc::new(Cell::new(None));
        {
            let area = area.clone();
            let state = Rc::clone(&state);
            let start = Rc::clone(&start);
            drag.connect_drag_begin(move |_, x, y| {
                let geometry =
                    WheelGeometry::new(f64::from(area.width()), f64::from(area.height()));
                match geometry.part_at(x, y) {
                    Some(part) => {
                        start.set(Some((x, y, part)));
                        apply_point(&state, &area, &geometry, x, y, part);
                    }
                    None => start.set(None),
                }
            });
        }
        {
            let area = area.clone();
            let state = Rc::clone(&state);
            let start = Rc::clone(&start);
            drag.connect_drag_update(move |_, dx, dy| {
                let Some((x, y, part)) = start.get() else {
                    return;
                };
                let geometry =
                    WheelGeometry::new(f64::from(area.width()), f64::from(area.height()));
                apply_point(&state, &area, &geometry, x + dx, y + dy, part);
            });
        }
        area.add_controller(drag);

        Self { area, state }
    }

    pub(crate) fn widget(&self) -> &DrawingArea {
        &self.area
    }

    pub(crate) fn hsv(&self) -> Hsv {
        self.state.borrow().hsv
    }

    pub(crate) fn set_hsv(&self, hsv: Hsv) {
        self.state.borrow_mut().hsv = hsv;
        self.area.queue_draw();
    }

    pub(crate) fn connect_changed(&self, watcher: impl Fn(Hsv) + 'static) {
        self.state.borrow_mut().watchers.push(Rc::new(watcher));
    }
}

/// A Cairo-drawn hue ring with an inscribed saturation/value square.
///
/// Clicking or dragging the ring changes the hue; clicking or dragging the
/// square changes saturation (horizontal) and value (vertical).
#[derive(Clone)]
pub struct TupaiColorWheel {
    core: WheelCore,
}

impl TupaiColorWheel {
    /// Builds a wheel seeded with `initial`.
    pub fn new(initial: AccentColor) -> Self {
        let core = WheelCore::new(Hsv::from_color(initial), WHEEL_SIZE);
        Self { core }
    }

    /// The drawing area, for packing into a dialog.
    pub fn widget(&self) -> &DrawingArea {
        self.core.widget()
    }

    /// The color currently under the markers.
    pub fn color(&self) -> AccentColor {
        self.core.hsv().color()
    }

    /// Moves the markers without notifying watchers.
    pub fn set_color(&self, color: AccentColor) {
        self.core.set_hsv(Hsv::from_color(color));
    }

    /// Registers a callback fired on every pointer-driven color change.
    pub fn connect_changed(&self, watcher: impl Fn(AccentColor) + 'static) {
        self.core.connect_changed(move |hsv| watcher(hsv.color()));
    }
}

fn apply_point(
    state: &Rc<RefCell<WheelState>>,
    area: &DrawingArea,
    geometry: &WheelGeometry,
    x: f64,
    y: f64,
    part: WheelPart,
) {
    let (hsv, watchers) = {
        let mut state = state.borrow_mut();
        match part {
            WheelPart::Ring => state.hsv.hue = geometry.hue_at(x, y),
            WheelPart::Square => {
                let (saturation, value) = geometry.saturation_value_at(x, y);
                state.hsv.saturation = saturation;
                state.hsv.value = value;
            }
        }
        (state.hsv, state.watchers.clone())
    };
    area.queue_draw();
    for watcher in watchers {
        watcher(hsv);
    }
}

/// Paints the ring, the saturation/value square and both markers.
fn paint(cr: &cairo::Context, width: f64, height: f64, hsv: Hsv) {
    if width <= 0.0 || height <= 0.0 {
        return;
    }
    let geometry = WheelGeometry::new(width, height);

    // Hue ring: short arcs keep every segment a solid hue instead of a
    // gradient with a visible seam.
    cr.set_line_cap(cairo::LineCap::Round);
    cr.set_line_width(geometry.ring_width);
    for step in 0..HUE_STEPS {
        let t0 = step as f64 / HUE_STEPS as f64;
        let t1 = (step + 1) as f64 / HUE_STEPS as f64;
        let color = AccentColor::from_hsv(t0 * 360.0, 1.0, 1.0);
        cr.set_source_rgb(
            f64::from(color.r) / 255.0,
            f64::from(color.g) / 255.0,
            f64::from(color.b) / 255.0,
        );
        cr.arc(
            geometry.cx,
            geometry.cy,
            geometry.ring_mid,
            t0 * TAU,
            t1 * TAU + 0.004,
        );
        let _ = cr.stroke();
    }

    // Saturation/value square: the pure hue, then a white-to-transparent
    // horizontal wash (saturation) and a transparent-to-black vertical wash
    // (value). That is exactly HSV's `S = x`, `V = 1 - y` mapping.
    let (x0, y0, side) = (geometry.x0, geometry.y0, geometry.side);
    cr.rectangle(x0, y0, side, side);
    let hue = AccentColor::from_hsv(hsv.hue, 1.0, 1.0);
    cr.set_source_rgb(
        f64::from(hue.r) / 255.0,
        f64::from(hue.g) / 255.0,
        f64::from(hue.b) / 255.0,
    );
    let _ = cr.fill();

    let white = cairo::LinearGradient::new(x0, y0, x0 + side, y0);
    white.add_color_stop_rgba(0.0, 1.0, 1.0, 1.0, 1.0);
    white.add_color_stop_rgba(1.0, 1.0, 1.0, 1.0, 0.0);
    cr.set_source(&white).ok();
    cr.rectangle(x0, y0, side, side);
    let _ = cr.fill();

    let black = cairo::LinearGradient::new(x0, y0, x0, y0 + side);
    black.add_color_stop_rgba(0.0, 0.0, 0.0, 0.0, 0.0);
    black.add_color_stop_rgba(1.0, 0.0, 0.0, 0.0, 1.0);
    cr.set_source(&black).ok();
    cr.rectangle(x0, y0, side, side);
    let _ = cr.fill();

    // Markers: a light ring with a dark hairline reads on every hue.
    let (hx, hy) = geometry.hue_point(hsv.hue);
    let marker = (geometry.ring_width * 0.42).max(4.0);
    cr.set_line_width(2.0);
    cr.set_source_rgba(1.0, 1.0, 1.0, 0.95);
    cr.arc(hx, hy, marker, 0.0, TAU);
    let _ = cr.stroke();
    cr.set_line_width(1.0);
    cr.set_source_rgba(0.0, 0.0, 0.0, 0.55);
    cr.arc(hx, hy, marker + 1.5, 0.0, TAU);
    let _ = cr.stroke();

    let (sx, sy) = geometry.sv_point(hsv.saturation, hsv.value);
    cr.set_line_width(2.0);
    cr.set_source_rgba(1.0, 1.0, 1.0, 0.95);
    cr.arc(sx, sy, 5.0, 0.0, TAU);
    let _ = cr.stroke();
    cr.set_line_width(1.0);
    cr.set_source_rgba(0.0, 0.0, 0.0, 0.6);
    cr.arc(sx, sy, 6.5, 0.0, TAU);
    let _ = cr.stroke();
}

/// Contrast readout shown under the preview: WCAG ratios on both extremes.
fn contrast_summary(color: AccentColor) -> String {
    let white = color.contrast_with(AccentColor::from_rgb(255, 255, 255));
    let ink = color.contrast_with(AccentColor::from_rgb(0x11, 0x13, 0x17));
    let grade = |ratio: f64| {
        if ratio >= 4.5 {
            "AA"
        } else if ratio >= 3.0 {
            "AA large"
        } else {
            "low"
        }
    };
    format!(
        "On white {white:.1}:1 ({}) · On ink {ink:.1}:1 ({})",
        grade(white),
        grade(ink)
    )
}

/// A modal color picker built from [`TupaiDialog`] and [`TupaiColorWheel`].
pub struct TupaiColorWheelDialog {
    dialog: TupaiDialog,
    wheel: TupaiColorWheel,
    hex: Entry,
    applied: Rc<RefCell<Option<Box<dyn Fn(AccentColor)>>>>,
}

impl TupaiColorWheelDialog {
    /// Builds the picker seeded with `initial`.
    pub fn new(parent: Option<&impl IsA<Window>>, initial: AccentColor) -> Self {
        let dialog = TupaiDialog::new(parent, "Color Wheel", 380, 520);
        let body = GtkBox::new(Orientation::Vertical, 12);
        body.set_margin_top(16);
        body.set_margin_bottom(16);
        body.set_margin_start(16);
        body.set_margin_end(16);

        let wheel = TupaiColorWheel::new(initial);
        body.append(wheel.widget());

        let hint = Label::new(Some(
            "Drag the ring for hue; drag the square for saturation and value.",
        ));
        hint.add_css_class("tupai-caption");
        hint.set_wrap(true);
        hint.set_halign(Align::Center);
        body.append(&hint);

        let preview = Rc::new(Cell::new(initial));
        let swatch = DrawingArea::new();
        swatch.set_content_width(30);
        swatch.set_content_height(30);
        swatch.update_property(&[gtk::accessible::Property::Label("Color preview")]);
        {
            let preview = Rc::clone(&preview);
            swatch.set_draw_func(move |_, cr, width, height| {
                paint_swatch(cr, f64::from(width), f64::from(height), preview.get());
            });
        }

        let hex = Entry::new();
        hex.set_placeholder_text(Some("#RRGGBB"));
        hex.set_width_chars(9);
        hex.set_max_width_chars(10);
        hex.set_text(&initial.to_hex());
        hex.update_property(&[gtk::accessible::Property::Label("Accent hex value")]);

        let row = GtkBox::new(Orientation::Horizontal, 10);
        row.set_halign(Align::Center);
        row.append(&swatch);
        row.append(&hex);
        body.append(&row);

        let contrast = Label::new(Some(&contrast_summary(initial)));
        contrast.add_css_class("tupai-caption");
        contrast.set_halign(Align::Center);
        body.append(&contrast);
        dialog.content().append(&body);

        let syncing = Rc::new(Cell::new(false));
        {
            let hex = hex.clone();
            let contrast = contrast.clone();
            let preview = Rc::clone(&preview);
            let swatch = swatch.clone();
            let syncing = Rc::clone(&syncing);
            wheel.connect_changed(move |color| {
                preview.set(color);
                swatch.queue_draw();
                contrast.set_label(&contrast_summary(color));
                if syncing.get() {
                    return;
                }
                let text = color.to_hex();
                if hex.text() != text {
                    syncing.set(true);
                    hex.set_text(&text);
                    syncing.set(false);
                }
            });
        }
        {
            let wheel = wheel.clone();
            let contrast = contrast.clone();
            let preview = Rc::clone(&preview);
            let swatch = swatch.clone();
            let syncing = Rc::clone(&syncing);
            hex.connect_changed(move |entry| {
                if syncing.get() {
                    return;
                }
                let text = entry.text();
                match AccentColor::from_hex(&text) {
                    Some(color) => {
                        entry.remove_css_class("tupai-invalid");
                        syncing.set(true);
                        wheel.set_color(color);
                        syncing.set(false);
                        preview.set(color);
                        swatch.queue_draw();
                        contrast.set_label(&contrast_summary(color));
                    }
                    None if text.trim().is_empty() => {
                        entry.remove_css_class("tupai-invalid");
                    }
                    None => entry.add_css_class("tupai-invalid"),
                }
            });
        }

        let cancel = Button::with_label("Cancel");
        cancel.add_css_class(style::SECONDARY);
        {
            let dialog = dialog.clone();
            cancel.connect_clicked(move |_| dialog.close());
        }
        let apply = Button::with_label("Apply");
        apply.add_css_class(style::PRIMARY);
        dialog.add_action(&cancel);
        dialog.add_action(&apply);

        let applied: Rc<RefCell<Option<Box<dyn Fn(AccentColor)>>>> = Rc::new(RefCell::new(None));
        {
            let wheel = wheel.clone();
            let applied = Rc::clone(&applied);
            let dialog = dialog.clone();
            apply.connect_clicked(move |_| {
                let color = wheel.color();
                if let Some(callback) = applied.borrow().as_ref() {
                    callback(color);
                }
                dialog.close();
            });
        }

        Self {
            dialog,
            wheel,
            hex,
            applied,
        }
    }

    /// Registers the callback run when `Apply` is pressed.
    pub fn connect_applied(&self, callback: impl Fn(AccentColor) + 'static) {
        *self.applied.borrow_mut() = Some(Box::new(callback));
    }

    /// The dialog chrome, for title or size tweaks.
    pub fn dialog(&self) -> &TupaiDialog {
        &self.dialog
    }

    /// The wheel widget.
    pub fn wheel(&self) -> &TupaiColorWheel {
        &self.wheel
    }

    /// The synced hex entry.
    pub fn hex_entry(&self) -> &Entry {
        &self.hex
    }

    /// Shows the picker.
    pub fn present(&self) {
        self.dialog.present();
    }
}

/// A circular preview of the picked color.
fn paint_swatch(cr: &cairo::Context, width: f64, height: f64, color: AccentColor) {
    let radius = (width.min(height) / 2.0 - 1.0).max(1.0);
    cr.set_source_rgb(
        f64::from(color.r) / 255.0,
        f64::from(color.g) / 255.0,
        f64::from(color.b) / 255.0,
    );
    cr.arc(width / 2.0, height / 2.0, radius, 0.0, TAU);
    let _ = cr.fill_preserve();
    cr.set_source_rgba(0.0, 0.0, 0.0, 0.35);
    cr.set_line_width(1.0);
    let _ = cr.stroke();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geometry_hit_tests_ring_square_and_outside() {
        let geometry = WheelGeometry::new(260.0, 260.0);
        // Centre is in the square, and so is a corner just inside it.
        assert_eq!(geometry.part_at(130.0, 130.0), Some(WheelPart::Square));
        assert_eq!(
            geometry.part_at(geometry.x0 + 1.0, geometry.y0 + 1.0),
            Some(WheelPart::Square)
        );
        // The hue ring is outside the square but inside the outer radius.
        assert_eq!(
            geometry.part_at(130.0 + geometry.ring_mid, 130.0),
            Some(WheelPart::Ring)
        );
        // Far outside the wheel is not a hit at all.
        assert_eq!(geometry.part_at(0.0, 0.0), None);
    }

    #[test]
    fn hue_and_saturation_value_mapping_round_trip() {
        let geometry = WheelGeometry::new(260.0, 260.0);
        let (x, y) = geometry.hue_point(90.0);
        assert!((geometry.hue_at(x, y) - 90.0).abs() < 0.001);
        let (x, y) = geometry.hue_point(300.0);
        assert!((geometry.hue_at(x, y) - 300.0).abs() < 0.001);

        let (x, y) = geometry.sv_point(0.25, 0.75);
        let (saturation, value) = geometry.saturation_value_at(x, y);
        assert!((saturation - 0.25).abs() < 1e-9);
        assert!((value - 0.75).abs() < 1e-9);

        // A drag past the square clamps instead of overshooting.
        let (saturation, value) =
            geometry.saturation_value_at(geometry.x0 + geometry.side * 3.0, geometry.y0 - 10.0);
        assert_eq!((saturation, value), (1.0, 1.0));
    }

    #[test]
    fn contrast_readout_reports_both_extremes() {
        // Black is maximally readable on white and barely distinct from ink.
        let summary = contrast_summary(AccentColor::from_rgb(0, 0, 0));
        assert!(summary.starts_with("On white 21.0:1 (AA)"), "{summary}");
        assert!(summary.contains("On ink 1.1:1 (low)"), "{summary}");

        // A mid-tone accent is neither extreme; both grades are still reported.
        let summary = contrast_summary(AccentColor::OCEAN);
        assert!(summary.contains("On white"), "{summary}");
        assert!(summary.contains("On ink"), "{summary}");
    }

    #[gtk::test]
    fn dialog_seeds_wheel_and_hex_and_applies() {
        let initial = AccentColor::DELIMA;
        let dialog = TupaiColorWheelDialog::new(None::<&gtk::Window>, initial);
        assert_eq!(dialog.wheel().color(), initial);
        assert_eq!(dialog.hex_entry().text(), initial.to_hex());
        let applied = Rc::new(Cell::new(None));
        {
            let applied = Rc::clone(&applied);
            dialog.connect_applied(move |color| applied.set(Some(color)));
        }
        assert_eq!(
            dialog.dialog().window().title().as_deref(),
            Some("Color Wheel")
        );
        assert_eq!(applied.get(), None);
    }
}
