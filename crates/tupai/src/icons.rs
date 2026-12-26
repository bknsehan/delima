//! Crisp vector glyphs for the window controls, drawn with Cairo.
//!
//! Every glyph is authored in a 10×10 design box and scaled to the widget, so
//! it stays sharp at any scale factor without raster assets. The stroke colour
//! comes from the widget's computed CSS `color`, which keeps hover/active
//! states entirely in the stylesheet.

use std::cell::Cell;
use std::rc::Rc;

use gtk::cairo;
use gtk::prelude::*;
use gtk::{Align, DrawingArea};

/// Glyph box in logical pixels.
pub(crate) const GLYPH_SIZE: i32 = 11;
/// Stroke width in logical pixels (converted per glyph scale below).
const STROKE: f64 = 1.4;

/// Which window-control glyph to paint.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Glyph {
    Minimize,
    Maximize,
    Restore,
    Close,
}

/// A glyph widget whose shape can be swapped without rebuilding it.
#[derive(Clone)]
pub(crate) struct GlyphIcon {
    area: DrawingArea,
    glyph: Rc<Cell<Glyph>>,
}

impl GlyphIcon {
    /// Builds a centered glyph widget.
    pub(crate) fn new(glyph: Glyph) -> Self {
        let area = DrawingArea::new();
        area.set_content_width(GLYPH_SIZE);
        area.set_content_height(GLYPH_SIZE);
        area.set_halign(Align::Center);
        area.set_valign(Align::Center);
        // The glyph must never intercept the button's press.
        area.set_can_target(false);

        let state = Rc::new(Cell::new(glyph));
        let draw_state = state.clone();
        area.set_draw_func(move |area, cr, width, height| {
            paint(
                cr,
                f64::from(width),
                f64::from(height),
                draw_state.get(),
                area.color(),
            );
        });

        Self { area, glyph: state }
    }

    /// The widget to put inside a button.
    pub(crate) fn widget(&self) -> &DrawingArea {
        &self.area
    }

    /// Swaps the shape and repaints.
    pub(crate) fn set_glyph(&self, glyph: Glyph) {
        if self.glyph.replace(glyph) != glyph {
            self.area.queue_draw();
        }
    }
}

fn paint(cr: &cairo::Context, width: f64, height: f64, glyph: Glyph, color: gtk::gdk::RGBA) {
    let size = width.min(height);
    if size <= 0.0 {
        return;
    }
    let scale = size / 10.0;

    cr.save().ok();
    cr.translate((width - size) / 2.0, (height - size) / 2.0);
    cr.scale(scale, scale);
    // Keep the stroke a constant 1.4 logical pixels regardless of glyph size.
    cr.set_line_width(STROKE / scale);
    cr.set_line_cap(cairo::LineCap::Round);
    cr.set_line_join(cairo::LineJoin::Round);
    cr.set_source_rgba(
        f64::from(color.red()),
        f64::from(color.green()),
        f64::from(color.blue()),
        f64::from(color.alpha()),
    );

    match glyph {
        Glyph::Minimize => {
            cr.move_to(2.4, 5.0);
            cr.line_to(7.6, 5.0);
        }
        Glyph::Maximize => rounded_rect(cr, 2.4, 2.4, 5.2, 5.2, 1.0),
        Glyph::Restore => {
            // Front square plus the visible top/right edges of the back one.
            rounded_rect(cr, 1.6, 3.4, 5.2, 5.2, 1.0);
            cr.move_to(3.2, 1.6);
            cr.line_to(8.4, 1.6);
            cr.line_to(8.4, 6.8);
        }
        Glyph::Close => {
            cr.move_to(2.5, 2.5);
            cr.line_to(7.5, 7.5);
            cr.move_to(7.5, 2.5);
            cr.line_to(2.5, 7.5);
        }
    }

    cr.stroke().ok();
    cr.restore().ok();
}

/// Appends a rounded-rectangle outline to the current path.
fn rounded_rect(cr: &cairo::Context, x: f64, y: f64, width: f64, height: f64, radius: f64) {
    let r = radius.min(width / 2.0).min(height / 2.0);
    let (right, bottom) = (x + width, y + height);
    let half_pi = std::f64::consts::FRAC_PI_2;

    cr.new_sub_path();
    cr.arc(right - r, y + r, r, -half_pi, 0.0);
    cr.arc(right - r, bottom - r, r, 0.0, half_pi);
    cr.arc(x + r, bottom - r, r, half_pi, 2.0 * half_pi);
    cr.arc(x + r, y + r, r, 2.0 * half_pi, 3.0 * half_pi);
    cr.close_path();
}

/// Preserve the selected hue, lifting or lowering very low-contrast accents.
fn ink(accent: crate::AccentColor, dark: bool) -> String {
    let background = if dark { 40 } else { 245 };
    let bg = crate::AccentColor::from_rgb(background, background, background);
    let (h, s, l) = accent.to_hsl();
    let mut color = accent;
    for step in 1..=20 {
        if color.contrast_with(bg) >= 3.0 {
            break;
        }
        let delta = f64::from(step) / 20.0;
        color = crate::AccentColor::from_hsl(h, s, if dark { l + delta } else { l - delta });
    }
    color.to_hex()
}

pub(crate) fn style_css(style: crate::IconStyle, accent: crate::AccentColor, dark: bool) -> String {
    use crate::IconStyle;
    if style == IconStyle::Monochrome {
        return "
.tupai-panel .tupai-indicator image, .tupai-peek-island image { color: rgba(255,255,255,0.93); }
.tupai-light-glass .tupai-panel .tupai-indicator image, .tupai-light-glass .tupai-peek-island image { color: rgba(16,18,22,0.9); }
".into();
    }
    let selectors = match style {
        IconStyle::Accent | IconStyle::Gradient => "image",
        _ => {
            "button:hover image, button:active image, button:checked image, .tupai-tray-page image"
        }
    };
    format!("
{selectors}, image.tupai-file-icon {{ color: {}; }}
.tupai-panel .tupai-indicator image:not(:disabled), .tupai-peek-island image:not(:disabled) {{ color: {}; }}
.tupai-light-glass .tupai-panel .tupai-indicator image:not(:disabled),
.tupai-light-glass .tupai-peek-island image:not(:disabled) {{ color: {}; }}
button.tupai-primary image, button.suggested-action image,
.tupai-sidebar-item.tupai-selected image, .tupai-tab.tupai-selected image,
.tupai-file-list row:selected image, .tupai-file-grid row:selected image {{ color: @cr_on_accent; }}
button.destructive-action image, button.tupai-destructive image,
.tupai-inline-warning image {{ color: inherit; }}
image.error {{ color: @cr_destructive; }}
image.warning {{ color: {}; }}
image:disabled, button:disabled image, .tupai-panel .tupai-indicator image:disabled {{ color: @cr_text_muted; }}
", ink(accent, dark), ink(accent, true), ink(accent, false), if dark { "#ffca48" } else { "#956200" })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AccentColor, IconStyle};

    #[gtk::test]
    fn icon_style_updates_panel_and_idle_controls() {
        let panel = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        panel.add_css_class("tupai-panel");
        let button = gtk::Button::new();
        button.add_css_class("tupai-indicator");
        let wifi = gtk::Image::from_icon_name("network-wireless-symbolic");
        button.set_child(Some(&wifi));
        panel.append(&button);
        let idle = gtk::Image::from_icon_name("edit-find-symbolic");
        panel.append(&idle);
        let window = gtk::Window::new();
        window.set_child(Some(&panel));
        window.present();
        let provider = gtk::CssProvider::new();
        let display = panel.display();
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_USER + 30,
        );
        let apply = |style| {
            let css = style_css(style, AccentColor::EMERALD, true);
            provider.load_from_string(&format!(
                "@define-color cr_text_muted #888; @define-color cr_on_accent #000; @define-color cr_destructive red; box {{ color: white; }} {css}"
            ));
            crate::test_support::settle();
        };
        apply(IconStyle::Monochrome);
        assert!(wifi.color().red() > 0.9);
        apply(IconStyle::Adaptive);
        assert!(wifi.color().red() < 0.1);
        assert!(idle.color().red() > 0.9);
        apply(IconStyle::Accent);
        assert!(idle.color().red() < 0.1);
        apply(IconStyle::Gradient);
        assert!(idle.color().red() < 0.1);
        button.set_sensitive(false);
        assert!((wifi.color().red() - wifi.color().green()).abs() < 0.01);
        window.close();
        gtk::style_context_remove_provider_for_display(&display, &provider);
    }
}
