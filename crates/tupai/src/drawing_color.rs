//! RGBA drawing colors and the Tupai drawing-color control.
//!
//! `TupaiColorWheel`/`TupaiColorWheelDialog` stay tied to opaque
//! [`AccentColor`] values. Paint-style tools also need an alpha channel, so
//! this module adds [`DrawingColor`] (straight RGBA), an inline
//! [`TupaiColorPicker`] built on the same Cairo wheel, and a compact
//! [`TupaiColorButton`] that opens the picker in a popover.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk::cairo;
use gtk::prelude::*;
use gtk::{
    Align, Box as GtkBox, Button, DrawingArea, Entry, Label, Orientation, Popover, Scale,
};

use crate::color_wheel::{Hsv, WheelCore};
use crate::theme::AccentColor;

/// A straight (non-premultiplied) 8-bit RGBA drawing color.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DrawingColor {
    /// Red channel.
    pub r: u8,
    /// Green channel.
    pub g: u8,
    /// Blue channel.
    pub b: u8,
    /// Alpha channel (`255` is opaque).
    pub a: u8,
}

impl DrawingColor {
    /// Opaque black.
    pub const BLACK: Self = Self::from_rgb(0, 0, 0);
    /// Opaque white.
    pub const WHITE: Self = Self::from_rgb(255, 255, 255);

    /// Builds an opaque color from RGB channels.
    pub const fn from_rgb(r: u8, g: u8, b: u8) -> Self {
        Self::from_rgba(r, g, b, 255)
    }

    /// Builds a color from RGBA channels.
    pub const fn from_rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    /// Builds an opaque drawing color from an accent color.
    pub const fn from_accent(color: AccentColor) -> Self {
        Self::from_rgb(color.r, color.g, color.b)
    }

    /// The opaque RGB part, for APIs that only accept [`AccentColor`].
    pub const fn to_accent(self) -> AccentColor {
        AccentColor::from_rgb(self.r, self.g, self.b)
    }

    /// Replaces the alpha channel.
    #[must_use]
    pub const fn with_alpha(self, a: u8) -> Self {
        Self { a, ..self }
    }

    /// Alpha as a `0.0..=1.0` fraction.
    #[must_use]
    pub fn opacity(self) -> f64 {
        f64::from(self.a) / 255.0
    }

    /// Replaces alpha from a `0.0..=1.0` fraction (clamped).
    #[must_use]
    pub fn with_opacity(self, opacity: f64) -> Self {
        let alpha = (opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
        self.with_alpha(alpha)
    }

    /// Hue in degrees, saturation and value in `0.0..=1.0`.
    ///
    /// Alpha is carried separately so hue/value edits never discard it.
    #[must_use]
    pub fn to_hsv(self) -> (f64, f64, f64) {
        self.to_accent().to_hsv()
    }

    /// Builds a color from HSV plus an explicit alpha channel.
    #[must_use]
    pub fn from_hsv(hue: f64, saturation: f64, value: f64, alpha: u8) -> Self {
        let rgb = AccentColor::from_hsv(hue, saturation, value);
        Self::from_rgba(rgb.r, rgb.g, rgb.b, alpha)
    }

    /// Parses `#RGB`, `#RGBA`, `#RRGGBB` or `#RRGGBBAA` (the `#` is optional).
    pub fn from_hex(value: &str) -> Option<Self> {
        let hex = value.trim().strip_prefix('#').unwrap_or(value.trim());
        if !hex.chars().all(|ch| ch.is_ascii_hexdigit()) {
            return None;
        }
        let nibble = |index: usize| -> Option<u8> {
            let ch = hex.as_bytes().get(index).copied()?;
            let digit = (ch as char).to_digit(16)? as u8;
            Some(digit * 17)
        };
        let pair = |index: usize| -> Option<u8> {
            u8::from_str_radix(hex.get(index..index + 2)?, 16).ok()
        };
        match hex.len() {
            3 => Some(Self::from_rgb(nibble(0)?, nibble(1)?, nibble(2)?)),
            4 => Some(Self::from_rgba(
                nibble(0)?,
                nibble(1)?,
                nibble(2)?,
                nibble(3)?,
            )),
            6 => Some(Self::from_rgb(pair(0)?, pair(2)?, pair(4)?)),
            8 => Some(Self::from_rgba(
                pair(0)?,
                pair(2)?,
                pair(4)?,
                pair(6)?,
            )),
            _ => None,
        }
    }

    /// `#rrggbb` for opaque colors, `#rrggbbaa` when alpha is not fully opaque.
    #[must_use]
    pub fn to_hex(self) -> String {
        if self.a == 255 {
            format!("#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
        } else {
            self.to_hex_rgba()
        }
    }

    /// Always eight digits: `#rrggbbaa`.
    #[must_use]
    pub fn to_hex_rgba(self) -> String {
        format!("#{:02x}{:02x}{:02x}{:02x}", self.r, self.g, self.b, self.a)
    }
}

/// Paints a checkerboard-backed RGBA swatch with a hairline border.
fn paint_swatch(cr: &cairo::Context, width: f64, height: f64, color: DrawingColor) {
    if width <= 0.0 || height <= 0.0 {
        return;
    }
    let cell: f64 = 5.0;
    let mut row = 0usize;
    let mut y = 0.0;
    while y < height {
        let mut col = 0usize;
        let mut x = 0.0;
        while x < width {
            let light = (row + col) % 2 == 0;
            if light {
                cr.set_source_rgb(0.91, 0.93, 0.95);
            } else {
                cr.set_source_rgb(0.78, 0.81, 0.85);
            }
            let w = cell.min(width - x);
            let h = cell.min(height - y);
            cr.rectangle(x, y, w, h);
            let _ = cr.fill();
            x += cell;
            col += 1;
        }
        y += cell;
        row += 1;
    }
    cr.set_source_rgba(
        f64::from(color.r) / 255.0,
        f64::from(color.g) / 255.0,
        f64::from(color.b) / 255.0,
        f64::from(color.a) / 255.0,
    );
    cr.rectangle(0.0, 0.0, width, height);
    let _ = cr.fill();

    cr.set_source_rgba(0.0, 0.0, 0.0, 0.28);
    cr.set_line_width(1.0);
    cr.rectangle(0.5, 0.5, (width - 1.0).max(0.0), (height - 1.0).max(0.0));
    let _ = cr.stroke();
}

struct PickerState {
    color: Cell<DrawingColor>,
    syncing: Cell<bool>,
    watchers: RefCell<Vec<Rc<dyn Fn(DrawingColor)>>>,
}

/// Inline RGBA picker: the Tupai hue/SV wheel, alpha slider, swatch and hex.
#[derive(Clone)]
pub struct TupaiColorPicker {
    root: GtkBox,
    core: WheelCore,
    alpha: Scale,
    hex: Entry,
    swatch: DrawingArea,
    alpha_value: Label,
    state: Rc<PickerState>,
}

impl TupaiColorPicker {
    /// Builds a picker seeded with `initial`.
    pub fn new(initial: DrawingColor) -> Self {
        let state = Rc::new(PickerState {
            color: Cell::new(initial),
            syncing: Cell::new(false),
            watchers: RefCell::new(Vec::new()),
        });

        let core = WheelCore::new(Hsv::from_color(initial.to_accent()), 210);

        let swatch = DrawingArea::new();
        swatch.set_content_width(28);
        swatch.set_content_height(28);
        swatch.set_halign(Align::Center);
        swatch.set_valign(Align::Center);
        swatch.update_property(&[gtk::accessible::Property::Label("Drawing color preview")]);
        {
            let state = Rc::clone(&state);
            swatch.set_draw_func(move |_, cr, width, height| {
                paint_swatch(
                    cr,
                    f64::from(width),
                    f64::from(height),
                    state.color.get(),
                );
            });
        }

        let hex = Entry::new();
        hex.set_placeholder_text(Some("#RRGGBB or #RRGGBBAA"));
        hex.set_width_chars(11);
        hex.set_max_width_chars(12);
        hex.set_text(&initial.to_hex());
        hex.set_hexpand(true);
        hex.update_property(&[gtk::accessible::Property::Label(
            "Drawing color hex RGBA value",
        )]);
        hex.set_tooltip_text(Some(
            "Type #RRGGBB or #RRGGBBAA to set the drawing color",
        ));

        let preview_row = GtkBox::new(Orientation::Horizontal, 8);
        preview_row.set_valign(Align::Center);
        preview_row.append(&swatch);
        preview_row.append(&hex);

        let alpha = Scale::with_range(Orientation::Horizontal, 0.0, 100.0, 1.0);
        alpha.set_draw_value(false);
        alpha.set_hexpand(true);
        alpha.set_size_request(120, -1);
        alpha.set_value(initial.opacity() * 100.0);
        alpha.update_property(&[gtk::accessible::Property::Label("Alpha percentage")]);
        alpha.set_tooltip_text(Some("Alpha (0–100%)"));

        let alpha_value = Label::new(Some(&format!("{:.0}%", initial.opacity() * 100.0)));
        alpha_value.add_css_class("tupai-value");
        alpha_value.set_width_chars(4);
        alpha_value.set_xalign(1.0);

        let alpha_row = GtkBox::new(Orientation::Horizontal, 8);
        alpha_row.set_valign(Align::Center);
        let alpha_label = Label::new(Some("Alpha"));
        alpha_label.set_halign(Align::Start);
        alpha_row.append(&alpha_label);
        alpha_row.append(&alpha);
        alpha_row.append(&alpha_value);

        let root = GtkBox::new(Orientation::Vertical, 8);
        root.add_css_class("tupai-color-picker");
        root.append(core.widget());
        root.append(&preview_row);
        root.append(&alpha_row);

        let this = Self {
            root,
            core,
            alpha,
            hex,
            swatch,
            alpha_value,
            state,
        };
        this.wire();
        this
    }

    fn wire(&self) {
        // Wheel drags update RGB while preserving the current alpha.
        {
            let state = Rc::clone(&self.state);
            let hex = self.hex.clone();
            let swatch = self.swatch.clone();
            self.core.connect_changed(move |hsv| {
                let alpha = state.color.get().a;
                let color = DrawingColor::from_hsv(hsv.hue, hsv.saturation, hsv.value, alpha);
                state.color.set(color);
                state.syncing.set(true);
                hex.remove_css_class("tupai-invalid");
                let text = color.to_hex();
                if hex.text() != text {
                    hex.set_text(&text);
                }
                state.syncing.set(false);
                swatch.queue_draw();
                emit_color(&state, color);
            });
        }

        // Alpha slider updates the alpha channel only.
        {
            let state = Rc::clone(&self.state);
            let hex = self.hex.clone();
            let swatch = self.swatch.clone();
            let alpha_value = self.alpha_value.clone();
            self.alpha.connect_value_changed(move |scale| {
                if state.syncing.get() {
                    return;
                }
                let alpha =
                    (scale.value().clamp(0.0, 100.0) / 100.0 * 255.0).round() as u8;
                let color = state.color.get().with_alpha(alpha);
                state.color.set(color);
                state.syncing.set(true);
                alpha_value.set_label(&format!("{:.0}%", scale.value()));
                hex.remove_css_class("tupai-invalid");
                let text = color.to_hex();
                if hex.text() != text {
                    hex.set_text(&text);
                }
                state.syncing.set(false);
                swatch.queue_draw();
                emit_color(&state, color);
            });
        }

        // Hex entry accepts #RGB/#RGBA/#RRGGBB/#RRGGBBAA.
        {
            let state = Rc::clone(&self.state);
            let core = self.core.clone();
            let alpha = self.alpha.clone();
            let alpha_value = self.alpha_value.clone();
            let swatch = self.swatch.clone();
            self.hex.connect_changed(move |entry| {
                if state.syncing.get() {
                    return;
                }
                let text = entry.text();
                match DrawingColor::from_hex(&text) {
                    Some(color) => {
                        entry.remove_css_class("tupai-invalid");
                        state.color.set(color);
                        state.syncing.set(true);
                        core.set_hsv(Hsv::from_color(color.to_accent()));
                        alpha.set_value(color.opacity() * 100.0);
                        alpha_value.set_label(&format!("{:.0}%", color.opacity() * 100.0));
                        swatch.queue_draw();
                        state.syncing.set(false);
                        emit_color(&state, color);
                    }
                    None if text.trim().is_empty() => {
                        entry.remove_css_class("tupai-invalid");
                    }
                    None => entry.add_css_class("tupai-invalid"),
                }
            });
        }
    }

    /// The picker column, for embedding in a dialog or side panel.
    pub fn widget(&self) -> &GtkBox {
        &self.root
    }

    /// The color currently held by the controls.
    pub fn color(&self) -> DrawingColor {
        self.state.color.get()
    }

    /// Moves every control without notifying watchers.
    pub fn set_color(&self, color: DrawingColor) {
        self.state.syncing.set(true);
        self.state.color.set(color);
        self.core
            .set_hsv(Hsv::from_color(color.to_accent()));
        self.hex.remove_css_class("tupai-invalid");
        let text = color.to_hex();
        if self.hex.text() != text {
            self.hex.set_text(&text);
        }
        self.alpha.set_value(color.opacity() * 100.0);
        self.alpha_value
            .set_label(&format!("{:.0}%", color.opacity() * 100.0));
        self.swatch.queue_draw();
        self.state.syncing.set(false);
    }

    /// Registers a callback fired on pointer, slider and hex changes.
    pub fn connect_changed(&self, watcher: impl Fn(DrawingColor) + 'static) {
        self.state.watchers.borrow_mut().push(Rc::new(watcher));
    }

    /// The synced hex entry.
    pub fn hex_entry(&self) -> &Entry {
        &self.hex
    }

    /// The alpha scale (`0..=100`).
    pub fn alpha_scale(&self) -> &Scale {
        &self.alpha
    }

    /// The wheel drawing area.
    pub fn wheel_widget(&self) -> &DrawingArea {
        self.core.widget()
    }
}

fn emit_color(state: &Rc<PickerState>, color: DrawingColor) {
    let watchers = state.watchers.borrow().clone();
    for watcher in watchers {
        watcher(color);
    }
}

/// Compact swatch button that opens a [`TupaiColorPicker`] popover.
#[derive(Clone)]
pub struct TupaiColorButton {
    button: Button,
    popover: Popover,
    picker: TupaiColorPicker,
    swatch: DrawingArea,
    label: Label,
    state: Rc<Cell<DrawingColor>>,
    watchers: Rc<RefCell<Vec<Rc<dyn Fn(DrawingColor)>>>>,
}

impl TupaiColorButton {
    /// Builds a swatch button seeded with `initial`.
    pub fn new(initial: DrawingColor) -> Self {
        let state = Rc::new(Cell::new(initial));
        let swatch = DrawingArea::new();
        swatch.set_content_width(20);
        swatch.set_content_height(20);
        swatch.set_valign(Align::Center);
        swatch.set_can_target(false);
        {
            let state = Rc::clone(&state);
            swatch.set_draw_func(move |_, cr, width, height| {
                paint_swatch(
                    cr,
                    f64::from(width),
                    f64::from(height),
                    state.get(),
                );
            });
        }
        let label = Label::new(Some(&initial.to_hex()));
        label.set_valign(Align::Center);
        let content = GtkBox::new(Orientation::Horizontal, 6);
        content.append(&swatch);
        content.append(&label);

        let button = Button::new();
        button.add_css_class("tupai-color-button");
        button.set_child(Some(&content));
        button.set_valign(Align::Center);
        button.update_property(&[gtk::accessible::Property::Label(&format!(
            "Drawing color {}",
            initial.to_hex()
        ))]);
        button.set_tooltip_text(Some(&format!(
            "Choose drawing color · {}",
            initial.to_hex()
        )));

        let picker = TupaiColorPicker::new(initial);
        let popover = Popover::new();
        popover.add_css_class("tupai-color-popover");
        popover.set_has_arrow(true);
        popover.set_child(Some(picker.widget()));
        popover.set_parent(&button);

        {
            let popover = popover.clone();
            button.connect_clicked(move |_| {
                if popover.is_visible() {
                    popover.popdown();
                } else {
                    popover.popup();
                }
            });
        }

        let watchers: Rc<RefCell<Vec<Rc<dyn Fn(DrawingColor)>>>> =
            Rc::new(RefCell::new(Vec::new()));
        {
            let state = Rc::clone(&state);
            let swatch = swatch.clone();
            let label = label.clone();
            let button = button.clone();
            let watchers = Rc::clone(&watchers);
            picker.connect_changed(move |color| {
                state.set(color);
                swatch.queue_draw();
                let hex = color.to_hex();
                if label.text() != hex {
                    label.set_text(&hex);
                }
                button.update_property(&[gtk::accessible::Property::Label(&format!(
                    "Drawing color {hex}"
                ))]);
                button.set_tooltip_text(Some(&format!("Choose drawing color · {hex}")));
                let callbacks = watchers.borrow().clone();
                for callback in callbacks {
                    callback(color);
                }
            });
        }

        Self {
            button,
            popover,
            picker,
            swatch,
            label,
            state,
            watchers,
        }
    }

    /// The button widget for packing into a toolbar.
    pub fn widget(&self) -> &Button {
        &self.button
    }

    /// The embedded picker, for direct control or tests.
    pub fn picker(&self) -> &TupaiColorPicker {
        &self.picker
    }

    /// The popover that owns the picker.
    pub fn popover(&self) -> &Popover {
        &self.popover
    }

    /// The current drawing color.
    pub fn color(&self) -> DrawingColor {
        self.state.get()
    }

    /// Updates the swatch and embedded picker without notifying watchers.
    pub fn set_color(&self, color: DrawingColor) {
        self.state.set(color);
        self.picker.set_color(color);
        self.swatch.queue_draw();
        let hex = color.to_hex();
        if self.label.text() != hex {
            self.label.set_text(&hex);
        }
        self.button
            .update_property(&[gtk::accessible::Property::Label(&format!(
                "Drawing color {hex}"
            ))]);
        self.button
            .set_tooltip_text(Some(&format!("Choose drawing color · {hex}")));
    }

    /// Registers a callback fired when the user picks a color.
    pub fn connect_changed(&self, watcher: impl Fn(DrawingColor) + 'static) {
        self.watchers.borrow_mut().push(Rc::new(watcher));
    }

    /// Shows or hides the hex label beside the swatch.
    ///
    /// The accessible label and tooltip always keep the color's hex value, so
    /// compact toolbars stay announceable.
    pub fn set_label_visible(&self, visible: bool) {
        self.label.set_visible(visible);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_round_trips_rgb_and_rgba() {
        let color = DrawingColor::from_rgba(0x12, 0x34, 0x56, 0x78);
        assert_eq!(color.to_hex(), "#12345678");
        assert_eq!(color.to_hex_rgba(), "#12345678");
        assert_eq!(DrawingColor::from_hex("#12345678"), Some(color));
        assert_eq!(
            DrawingColor::from_hex("#1358"),
            Some(DrawingColor::from_rgba(0x11, 0x33, 0x55, 0x88))
        );
        let opaque = DrawingColor::from_rgb(0x12, 0x34, 0x56);
        assert_eq!(opaque.to_hex(), "#123456");
        assert_eq!(DrawingColor::from_hex("123"), Some(DrawingColor::from_rgb(0x11, 0x22, 0x33)));
        assert_eq!(DrawingColor::from_hex("#12345"), None);
        assert_eq!(DrawingColor::from_hex("#gggggg"), None);
        assert_eq!(DrawingColor::from_hex(""), None);
    }

    #[test]
    fn hsv_keeps_alpha_and_opacity_clamps() {
        let color = DrawingColor::from_hsv(240.0, 1.0, 1.0, 128);
        assert_eq!((color.r, color.g, color.b, color.a), (0, 0, 255, 128));
        assert_eq!(color.with_opacity(2.0).a, 255);
        assert_eq!(color.with_opacity(-1.0).a, 0);
        assert_eq!(
            DrawingColor::from_accent(AccentColor::DELIMA).to_accent(),
            AccentColor::DELIMA
        );
    }

    #[gtk::test]
    fn picker_and_button_seed_and_sync() {
        let initial = DrawingColor::from_rgba(0x2f, 0x6b, 0xed, 0x80);
        let picker = TupaiColorPicker::new(initial);
        assert_eq!(picker.color(), initial);
        assert_eq!(picker.hex_entry().text(), initial.to_hex());
        picker.set_color(DrawingColor::from_rgb(0x10, 0x20, 0x30));
        assert_eq!(picker.color(), DrawingColor::from_rgb(0x10, 0x20, 0x30));
        assert_eq!(picker.hex_entry().text(), "#102030");

        let button = TupaiColorButton::new(initial);
        assert_eq!(button.color(), initial);
        let seen = Rc::new(Cell::new(None));
        {
            let seen = Rc::clone(&seen);
            button.connect_changed(move |color| seen.set(Some(color)));
        }
        // Drive the picker's hex entry as a user edit would.
        button.picker().hex_entry().set_text("#112233");
        assert_eq!(button.color(), DrawingColor::from_rgb(0x11, 0x22, 0x33));
        assert_eq!(seen.get(), Some(DrawingColor::from_rgb(0x11, 0x22, 0x33)));
        button.set_color(DrawingColor::from_rgb(1, 2, 3));
        assert_eq!(button.color(), DrawingColor::from_rgb(1, 2, 3));
        assert_eq!(
            seen.get(),
            Some(DrawingColor::from_rgb(0x11, 0x22, 0x33)),
            "programmatic set_color must not notify watchers"
        );
    }
}
