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
